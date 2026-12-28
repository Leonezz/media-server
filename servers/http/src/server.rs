mod cors;
pub(crate) mod delivery;
mod egress;
pub(crate) mod watch_delivery;

use delivery::{ListenerDelivery, PendingRequest, Protocol};

use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::{
    http::{Method, StatusCode},
    routing::{delete, get, patch, post},
};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use ice_formats::IceServerConfig;
use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, playback::Playback, tls::ServerTlsAcceptor};
use stream_center::stream_center::StreamCenterHandle;

use crate::{
    config::{DynamicCertHashesGetter, RelayManagement, ServerProtocolsInfo},
    errors::{HttpServerError, HttpServerResult},
    routes,
    sessions::{
        cmaf_packager::{CmafPackagerConfig, CmafPackagerManager},
        httpfmp4::session::HttpFmp4SessionConfig,
    },
};

#[derive(Clone)]
pub struct HttpServerContext {
    pub protocols_info: watch::Receiver<ServerProtocolsInfo>,
    pub moq_cert_hashes_getter: Option<DynamicCertHashesGetter>,
    pub relays: Option<Arc<dyn RelayManagement>>,
    pub node: Option<crate::node::NodeEndpoint>,
    pub playback: Playback,
    pub stream_center: StreamCenterHandle,
    pub signaling: Option<webrtc_signaling::WebRtcSignaling>,
    pub observability: ObservabilityHub,
    pub auth: AdmissionService,
    pub client_ice_servers: Vec<IceServerConfig>,
    pub cmaf_packager: CmafPackagerManager,
    pub vod_archive: Option<Arc<crate::sessions::vod::VodArchiveManager>>,
    pub httpfmp4_config: HttpFmp4SessionConfig,
    pub httpflv_chunk_size: std::num::NonZeroU32,
}

/// Idle node agents must not consume media or management query slots.
pub(crate) const NODE_WATCH_LIMIT: usize = 8;

/// Only the host needs to wait for the final node notification. No access
/// to the router, listeners or other admission lanes is required.
pub struct NodeWatchDrain(Arc<Semaphore>);

impl NodeWatchDrain {
    /// Taking the entire lane queues behind active bodies and prevents
    /// new admission. A deadline bounds even a permanently blocked peer.
    pub async fn drain_until(self, deadline: tokio::time::Instant) {
        let drained =
            tokio::time::timeout_at(deadline, self.0.acquire_many(NODE_WATCH_LIMIT as u32)).await;
        self.0.close();
        // A closed lane has already stopped admitting watches.
        if let Err(error) = drained {
            tracing::warn!(
                operation = "http.node.drain",
                code = "node.drain_timeout",
                remaining = NODE_WATCH_LIMIT.saturating_sub(self.0.available_permits()),
                %error,
                "Ending node watch drain at the shutdown deadline"
            );
        }
    }
}

/// Limits are shared by all routers using this capacity. Requests
/// that stream live data hold the lease until EOF, failure or early drop.
#[derive(Clone)]
pub struct Capacity {
    opens: Arc<Semaphore>,
    control: Arc<Semaphore>,
    ws_control: Arc<Semaphore>,
    delete: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    node_watches: Arc<Semaphore>,
    ingest: Arc<Semaphore>,
    queries: Arc<Semaphore>,
    profile: Arc<Semaphore>,
}
impl Capacity {
    pub fn new(opens: usize, streams: usize) -> Self {
        Self {
            opens: Arc::new(Semaphore::new(opens)),
            streams: Arc::new(Semaphore::new(streams)),
            node_watches: Arc::new(Semaphore::new(NODE_WATCH_LIMIT)),
            ingest: Arc::new(Semaphore::new(64)),
            control: Arc::new(Semaphore::new(32)),
            ws_control: Arc::new(Semaphore::new(64)),
            delete: Arc::new(Semaphore::new(16)),
            queries: Arc::new(Semaphore::new(64)),
            profile: Arc::new(Semaphore::new(1)),
        }
    }

    pub fn available_streams(&self) -> usize {
        self.streams.available_permits()
    }

    pub fn node_watch_drain(&self) -> NodeWatchDrain {
        NodeWatchDrain(self.node_watches.clone())
    }

    #[cfg(test)]
    pub(crate) fn available_node_watches(&self) -> usize {
        self.node_watches.available_permits()
    }
}

/// Shared handle to the per-listener `control` semaphore acquired transiently by
/// WebRTC WebSocket commands so idle WS connections never starve HTTP PATCH/DELETE.
#[derive(Clone)]
pub(crate) struct ControlPermits(pub Arc<Semaphore>);

/// Managed `JoinSet` tracking upgraded WebSocket tasks so server shutdown awaits them.
#[derive(Clone, Default)]
pub(crate) struct WsTasks(Arc<std::sync::Mutex<tokio::task::JoinSet<()>>>);

impl WsTasks {
    pub(crate) fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Ok(mut set) = self.0.lock() {
            while let Some(res) = set.try_join_next() {
                if let Err(err) = res {
                    yams_diagnostics::log_task_exit!("http.ws", &err);
                }
            }
            set.spawn(fut);
        }
    }

    pub(crate) async fn shutdown_and_wait(&self, deadline: std::time::Duration) {
        let mut set = match self.0.lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(_) => return,
        };
        let _ = tokio::time::timeout(deadline, async {
            while let Some(res) = set.join_next().await {
                if let Err(err) = res {
                    yams_diagnostics::log_task_exit!("http.ws", &err);
                }
            }
        })
        .await;
        set.abort_all();
        while let Some(res) = set.join_next().await {
            if let Err(err) = res {
                yams_diagnostics::log_task_exit!("http.ws", &err);
            }
        }
    }
}
/// Transferred into a `101 Switching Protocols` response extension so `limit_request`
/// hands ownership of the acquired semaphore permit to the upgraded WebSocket task.
#[derive(Clone)]
pub(crate) struct UpgradePermitSender(
    pub  Arc<
        std::sync::Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::OwnedSemaphorePermit>>>,
    >,
);

async fn limit_request(
    axum::extract::State(capacity): axum::extract::State<Capacity>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    use axum::{
        body::{Body, HttpBody},
        extract::MatchedPath,
    };
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or("", |p| p.as_str());
    let media = Protocol::from_route(route);
    let sse = matches!(route, "/rest/v1/events/stream" | routes::NODE_WATCH_PATH);
    let is_vod = route == "/vod/v1/{app}/{stream}/{file}";
    let streaming = sse
        || (is_vod && req.method() == Method::GET)
        || matches!(media, Some(Protocol::Flv | Protocol::Fmp4 | Protocol::Dash));
    // Axum GET handlers otherwise run the full subscription/profile for HEAD.
    if req.method() == Method::HEAD
        && (media.is_some() || sse || matches!(route, "/debug/pprof/profile" | routes::NODE_PATH))
    {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    let lane = match (req.method(), route) {
        (&Method::GET, "/debug/pprof/profile") => capacity.profile,
        (&Method::GET, routes::NODE_WATCH_PATH) => capacity.node_watches,
        (&Method::GET, "/webrtc/v1/resource/{session_id}/ws") => capacity.ws_control,
        (&Method::DELETE, "/webrtc/v1/resource/{session_id}/layer") => capacity.control,
        (&Method::DELETE, "/webrtc/v1/resource/{session_id}" | "/rest/v1/relays/{id}")
        | (&Method::POST, "/rest/v1/relays/{id}/stop") => capacity.delete,
        (&Method::POST, "/rest/v1/relays" | "/rest/v1/relays/{id}/start") => capacity.control,
        (&Method::POST, "/webrtc/v1/whep/{app}/{stream}" | "/webrtc/v1/whip/{app}/{stream}") => {
            capacity.opens
        }
        (&Method::POST | &Method::PUT, _) if media == Some(Protocol::CmafIngest) => capacity.ingest,
        (&Method::PATCH, _) => capacity.control,
        (&Method::GET, "/vod/v1/{app}/{stream}/{file}") => capacity.streams,
        (&Method::GET, _) if sse || media.is_some_and(|p| p != Protocol::CmafIngest) => {
            capacity.streams
        }
        _ => capacity.queries,
    };
    let lease = lane
        .try_acquire_owned()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // Cancel below media_response so that a shutdown before headers is still
    // one HTTP result. Use the same listener signal while streaming the body.
    let shutdown = req.extensions().get::<CancellationToken>().cloned();
    let mut response = if let Some(stop) = &shutdown {
        // Use the same decision as the responder even if shutdown drops
        // the request future while a dispatcher is starting a mutation.
        let decision = (route.starts_with("/webrtc/v1/resource/")
            && matches!(*req.method(), Method::PATCH | Method::DELETE))
        .then(webrtc_signaling::MutationDecision::default);
        let relay = (route.starts_with("/rest/v1/relays")
            && matches!(*req.method(), Method::POST | Method::DELETE))
        .then(routes::relays::Dispatch::default);
        if let Some(relay) = &relay {
            req.extensions_mut().insert(relay.clone());
        }
        if let Some(decision) = &decision {
            req.extensions_mut().insert(decision.clone());
        }
        let response = next.run(req);
        tokio::pin!(response);
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                use axum::response::IntoResponse;
                if relay.is_some_and(|relay| relay.submitted()) {
                    return Ok(routes::relays::unknown_response());
                }
                if let Some(decision) = decision {
                    let outcome = decision.abandon();
                    if matches!(outcome, webrtc_signaling::WebRtcSignalingError::OutcomeUnknown) {
                        // A reply may already be queued in this poll. Never start
                        // a new dispatch while draining an existing decision.
                        use futures::FutureExt;
                        if let Some(confirmed) = response.now_or_never() {
                            return Ok(confirmed);
                        }
                    }
                    return Ok(HttpServerError::from(outcome).into_response());
                }
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            },
            response = &mut response => response,
        }
    } else {
        next.run(req).await
    };
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(UpgradePermitSender(slot)) = response.extensions_mut().remove()
            && let Ok(mut guard) = slot.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(lease);
        }
        return Ok(response);
    }
    if !streaming
        || !response.status().is_success()
        || response.body().size_hint().exact().is_some()
    {
        return Ok(response);
    }
    Ok(response.map(|body| {
        Body::new(LeasedBody {
            stream: Some((body, lease)),
            shutdown: shutdown.map(|stop| Box::pin(stop.cancelled_owned())),
            fail_on_shutdown: media == Some(Protocol::Dash) || is_vod,
        })
    }))
}

#[derive(Debug, thiserror::Error)]
#[error("server shut down before the response transfer completed")]
struct InterruptedTransfer;

/// Release the stream and its permit together, even when the caller keeps
/// the empty wrapper. Poll HTTP frames directly so trailers and hints survive.
struct LeasedBody {
    stream: Option<(axum::body::Body, tokio::sync::OwnedSemaphorePermit)>,
    shutdown: Option<Pin<Box<WaitForCancellationFutureOwned>>>,
    fail_on_shutdown: bool,
}
impl http_body::Body for LeasedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let Some((body, _)) = this.stream.as_mut() else {
            return Poll::Ready(None);
        };
        let frame = if this
            .shutdown
            .as_mut()
            .is_some_and(|stop| stop.as_mut().poll(cx).is_ready())
        {
            // EOF certifies the end of a DASH segment or Content-Length VOD transfer.
            // A partial transfer must fail on the wire even when observability is disabled.
            Poll::Ready(
                this.fail_on_shutdown
                    .then(|| Err(axum::Error::new(InterruptedTransfer))),
            )
        } else {
            Pin::new(&mut *body).poll_frame(cx)
        };
        if let Poll::Ready(result) = &frame
            && (!matches!(result, Some(Ok(_))) || body.is_end_stream())
        {
            this.stream.take();
            this.shutdown.take();
        }
        frame
    }
    fn size_hint(&self) -> http_body::SizeHint {
        self.stream.as_ref().map_or_else(
            || http_body::SizeHint::with_exact(0),
            |(body, _)| body.size_hint(),
        )
    }
    fn is_end_stream(&self) -> bool {
        self.stream
            .as_ref()
            .is_none_or(|(body, _)| body.is_end_stream())
    }
}

pub struct HttpServer {
    listener: tokio::net::TcpListener,
    context: HttpServerContext,
    tls: Option<ServerTlsAcceptor>,
    capacity: Capacity,
    owns_packager_shutdown: bool,
    /// Only a standalone listener owns its discovery snapshot.
    local_discovery: Option<watch::Sender<ServerProtocolsInfo>>,
}

impl HttpServer {
    pub fn default_capacity() -> Capacity {
        Capacity::new(16, 512)
    }

    pub fn try_new(
        listener: tokio::net::TcpListener,
        stream_center: StreamCenterHandle,
        signaling: Option<webrtc_signaling::WebRtcSignaling>,
        auth: AdmissionService,
    ) -> std::io::Result<Self> {
        auth.check_listener(listener.local_addr()?.ip())?;
        let (local_discovery, protocols_info) = watch::channel(
            ServerProtocolsInfo::from_http_port(listener.local_addr()?.port()),
        );
        Ok(Self {
            listener,
            context: HttpServerContext {
                protocols_info,
                moq_cert_hashes_getter: None,
                relays: None,
                node: None,
                playback: Default::default(),
                stream_center,
                signaling,
                observability: ObservabilityHub::noop(),
                auth,
                client_ice_servers: Vec::new(),
                cmaf_packager: CmafPackagerManager::default(),
                vod_archive: None,
                httpfmp4_config: HttpFmp4SessionConfig::default(),
                httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
            },
            tls: None,
            capacity: Self::default_capacity(),
            owns_packager_shutdown: true,
            local_discovery: Some(local_discovery),
        })
    }

    pub fn with_tls(mut self, tls: ServerTlsAcceptor) -> Self {
        if let Some(local) = &self.local_discovery {
            local.send_modify(|info| {
                if info.http.enabled {
                    info.https = std::mem::take(&mut info.http);
                }
            });
        }
        self.tls = Some(tls);
        self
    }

    pub fn with_capacity(mut self, capacity: Capacity) -> Self {
        self.capacity = capacity;
        self
    }

    pub fn capacity(&self) -> &Capacity {
        &self.capacity
    }

    /// Inject a host-owned shared [`CmafPackagerManager`]. The host becomes responsible
    /// for calling `shutdown()` / `shutdown_and_wait()` after all listeners exit.
    pub fn with_shared_cmaf_packager(mut self, packager: CmafPackagerManager) -> Self {
        self.context.cmaf_packager = packager;
        self.owns_packager_shutdown = false;
        self
    }

    pub fn context(&self) -> &HttpServerContext {
        &self.context
    }

    pub fn with_httpflv_chunk_size(mut self, chunk_size: std::num::NonZeroU32) -> Self {
        self.context.httpflv_chunk_size = chunk_size;
        self
    }

    pub fn with_cmaf_packager_config(mut self, config: CmafPackagerConfig) -> Self {
        self.context.cmaf_packager = CmafPackagerManager::new(config);
        if let Some(ref vod) = self.context.vod_archive {
            self.context.cmaf_packager.set_vod_archive(vod.clone());
        }
        self
    }

    pub fn with_vod_archive(
        self,
        config: crate::sessions::vod::VodArchiveConfig,
    ) -> std::io::Result<Self> {
        let manager = Arc::new(crate::sessions::vod::VodArchiveManager::try_new(config)?);
        Ok(self.with_shared_vod_archive(manager))
    }

    /// Inject a host-owned shared [`VodArchiveManager`] so HTTP, HTTPS, and HTTP/3
    /// listeners share one disk-usage ledger and recording store.
    pub fn with_shared_vod_archive(
        mut self,
        manager: Arc<crate::sessions::vod::VodArchiveManager>,
    ) -> Self {
        self.context.cmaf_packager.set_vod_archive(manager.clone());
        self.context.vod_archive = Some(manager);
        self
    }

    pub fn with_httpfmp4_config(mut self, config: HttpFmp4SessionConfig) -> Self {
        self.context.httpfmp4_config = config;
        self
    }

    pub fn with_observability(mut self, observability: ObservabilityHub) -> Self {
        self.context.observability = observability;
        self
    }

    pub fn with_client_ice_servers(mut self, client_ice_servers: Vec<IceServerConfig>) -> Self {
        self.context.client_ice_servers = client_ice_servers;
        self
    }

    pub fn with_protocols_info(self, protocols_info: ServerProtocolsInfo) -> Self {
        self.with_protocols_watch(watch::channel(protocols_info).1)
    }

    /// Wait for the host to publish HTTP availability before accepting queued
    /// connections. A static, enabled snapshot is ready immediately.
    pub fn with_protocols_watch(
        mut self,
        protocols_info: watch::Receiver<ServerProtocolsInfo>,
    ) -> Self {
        self.local_discovery = None;
        self.context.protocols_info = protocols_info;
        self
    }

    pub fn with_moq_cert_hashes_getter(mut self, getter: DynamicCertHashesGetter) -> Self {
        self.context.moq_cert_hashes_getter = Some(getter);
        self
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.context.playback = playback;
        self
    }

    pub fn with_relay_management(mut self, relays: Arc<dyn RelayManagement>) -> Self {
        self.context.relays = Some(relays);
        self
    }

    pub fn with_node(mut self, node: crate::node::NodeEndpoint) -> Self {
        self.context.node = Some(node);
        self
    }

    pub fn build_router(context: HttpServerContext) -> axum::Router {
        Self::build_router_with_capacity(context, Self::default_capacity())
    }

    pub fn build_router_with_capacity(
        context: HttpServerContext,
        capacity: Capacity,
    ) -> axum::Router {
        Self::router_with_capacity(context, capacity, None)
    }
    fn router_with_capacity(
        context: HttpServerContext,
        capacity: Capacity,
        ws_tasks: Option<WsTasks>,
    ) -> axum::Router {
        let router = axum::Router::new()
            .route("/rest/v1/hello", get(routes::hello::hello))
            .route(routes::NODE_PATH, get(routes::node::snapshot))
            .route(routes::NODE_WATCH_PATH, get(routes::node::watch))
            .route("/metrics", get(routes::observability::serve_prometheus))
            .route(
                "/rest/v1/server-info",
                get(routes::observability::serve_server_info),
            )
            .route(
                "/rest/v1/moq-endpoint",
                get(routes::observability::serve_moq_endpoint),
            )
            .route(
                "/rest/v1/overview",
                get(routes::observability::serve_overview),
            )
            .route(
                "/rest/v1/system/cpu",
                get(routes::observability::serve_system_cpu),
            )
            .route(
                "/debug/pprof/profile",
                get(routes::observability::serve_cpu_profile),
            )
            .route(
                "/rest/v1/relays",
                get(routes::relays::read).post(routes::relays::write),
            )
            .route(
                "/rest/v1/relays/{id}",
                get(routes::relays::read).delete(routes::relays::write),
            )
            .route("/rest/v1/relays/{id}/start", post(routes::relays::write))
            .route("/rest/v1/relays/{id}/stop", post(routes::relays::write))
            .route("/rest/v1/streams", get(routes::observability::list_streams))
            .route(
                "/rest/v1/streams/{app}/{stream}",
                get(routes::observability::get_stream),
            )
            .route(
                "/rest/v1/sessions",
                get(routes::observability::list_sessions),
            )
            .route(
                "/rest/v1/sessions/{session_id}",
                get(routes::observability::get_session),
            )
            .route("/rest/v1/events", get(routes::observability::list_events))
            .route(
                "/rest/v1/events/stream",
                get(routes::observability::stream_events),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                context.clone(),
                routes::media::management,
            ))
            .route(
                "/live_stream/v1/{app}/{stream}",
                get(routes::httpflv::serve),
            )
            .route("/ws/v1/flv/{app}/{stream}", get(routes::ws::serve_flv))
            .route("/fmp4/v1/{app}/{stream}", get(routes::httpfmp4::serve_pull))
            .route("/ws/v1/fmp4/{app}/{stream}", get(routes::ws::serve_fmp4))
            .route(
                "/cmaf/v1/{app}/{stream}",
                post(routes::cmaf::serve_ingest).put(routes::cmaf::serve_ingest),
            )
            .route("/hls/v1/{app}/{stream}/{file}", get(routes::hls::serve))
            .route(
                "/hls/v1/{app}/{stream}/layers/{layer}/{file}",
                get(routes::hls::serve),
            )
            .route(
                "/hls/v1/{app}/{stream}/instances/{instance}/{file}",
                get(routes::hls::serve),
            )
            .route(
                "/hls/v1/{app}/{stream}/layers/{layer}/instances/{instance}/{file}",
                get(routes::hls::serve),
            )
            .route("/dash/v1/{app}/{stream}/{file}", get(routes::dash::serve))
            .route(
                "/dash/v1/{app}/{stream}/layers/{layer}/{file}",
                get(routes::dash::serve),
            )
            .route(
                "/dash/v1/{app}/{stream}/instances/{instance}/{file}",
                get(routes::dash::serve),
            )
            .route(
                "/dash/v1/{app}/{stream}/layers/{layer}/instances/{instance}/{file}",
                get(routes::dash::serve),
            )
            .route(
                "/vod/v1/{app}/{stream}/{file}",
                get(routes::vod::serve).head(routes::vod::serve),
            );
        let router = if context.signaling.is_some() {
            router
                .route(
                    "/webrtc/v1/whip/{app}/{stream}",
                    post(routes::whip::serve).options(routes::whip::discover_ice),
                )
                .route(
                    "/webrtc/v1/whep/{app}/{stream}",
                    post(routes::whep::serve).options(routes::whip::discover_ice),
                )
                .route(
                    "/webrtc/v1/resource/{session_id}",
                    delete(routes::whip::delete_resource).patch(routes::whip::patch_resource),
                )
                .route(
                    "/webrtc/v1/resource/{session_id}/layer",
                    patch(routes::whep::select_layer).delete(routes::whep::reset_layer),
                )
                .route(
                    "/webrtc/v1/resource/{session_id}/ws",
                    get(routes::ws::serve_webrtc_ws),
                )
        } else {
            router
        };
        let media_ctx = context.clone();
        let control_permits = ControlPermits(capacity.control.clone());
        let router = router
            .route_layer(axum::middleware::from_fn_with_state(
                capacity,
                limit_request,
            ))
            .layer(axum::Extension(control_permits))
            .layer(axum::middleware::from_fn_with_state(
                media_ctx,
                media_response,
            ))
            .layer(axum::Extension(ListenerDelivery::new(
                context.observability.is_active(),
            )))
            .layer(axum::middleware::from_fn_with_state(
                context.auth.browser_origins().clone(),
                cors::handle,
            ))
            .with_state(context);
        if let Some(tasks) = ws_tasks {
            router.layer(axum::Extension(tasks))
        } else {
            router
        }
    }

    pub(crate) async fn serve_h1_or_h2<IO>(
        io: IO,
        is_h2: bool,
        peer: std::net::SocketAddr,
        app: axum::Router,
        stop: CancellationToken,
        observe_writes: bool,
    ) where
        IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        use axum::{body::Body, extract::ConnectInfo};
        use hyper::{
            server::conn::{http1, http2},
            service::service_fn,
        };
        use hyper_util::rt::{TokioIo, TokioTimer};
        use std::sync::Mutex;
        use std::time::Duration;
        use tokio::task::JoinSet;
        use tower::ServiceExt;

        #[derive(Clone)]
        struct ConnectionExecutor(Arc<Mutex<JoinSet<()>>>);
        impl ConnectionExecutor {
            fn new() -> Self {
                Self(Arc::new(Mutex::new(JoinSet::new())))
            }
            fn abort_all(&self) {
                self.0.lock().unwrap_or_else(|e| e.into_inner()).abort_all();
            }
        }
        impl Drop for ConnectionExecutor {
            fn drop(&mut self) {
                // Only abort when the last handle (the connection owner) drops.
                if Arc::strong_count(&self.0) == 1 {
                    self.abort_all();
                }
            }
        }
        impl<F> hyper::rt::Executor<F> for ConnectionExecutor
        where
            F: Future + Send + 'static,
            F::Output: Send + 'static,
        {
            fn execute(&self, fut: F) {
                let mut tasks = self.0.lock().unwrap_or_else(|e| e.into_inner());
                while tasks.try_join_next().is_some() {}
                tasks.spawn(async move {
                    // Hyper owns one task per H2 stream. Dropping just this
                    // future resets that stream, leaving siblings running.
                    drop(watch_delivery::drive(fut).await);
                });
            }
        }

        let shutdown = stop.clone();
        let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            let app = app.clone();
            let stop = stop.clone();
            async move {
                let mut req = req.map(Body::new);
                req.extensions_mut().insert(ConnectInfo(peer));
                req.extensions_mut().insert(stop.clone());
                app.oneshot(req)
                    .await
                    .map(|response| watch_delivery::protect(response, is_h2, &stop))
            }
        });
        let socket = egress::observe_socket(io, observe_writes);
        let result = if is_h2 {
            let exec = ConnectionExecutor::new();
            let conn = http2::Builder::new(exec.clone())
                .timer(TokioTimer::new())
                .max_concurrent_streams(128)
                .max_header_list_size(16 * 1024)
                .max_send_buf_size(256 * 1024)
                .keep_alive_interval(Some(Duration::from_secs(30)))
                .keep_alive_timeout(Duration::from_secs(10))
                .serve_connection(TokioIo::new(socket), service);
            tokio::pin!(conn);
            let res = tokio::select! {
                result = &mut conn => result,
                _ = shutdown.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            exec.abort_all();
            res
        } else {
            let conn = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_buf_size(64 * 1024)
                .serve_connection(TokioIo::new(socket), service)
                .with_upgrades();
            tokio::pin!(conn);
            let Some(result) = watch_delivery::drive(async {
                tokio::select! {
                    result = &mut conn => result,
                    _ = shutdown.cancelled() => {
                        conn.as_mut().graceful_shutdown();
                        conn.await
                    }
                }
            })
            .await
            else {
                return;
            };
            result
        };
        if let Err(error) = result {
            tracing::debug!(%peer, h2 = is_h2, closed = error.is_closed(), "HTTP connection ended");
        }
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> HttpServerResult<()> {
        use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

        struct PackagerShutdownGuard {
            packager: Option<CmafPackagerManager>,
            bridge_abort: Option<tokio::task::AbortHandle>,
        }
        impl Drop for PackagerShutdownGuard {
            fn drop(&mut self) {
                if let Some(abort) = self.bridge_abort.take() {
                    abort.abort();
                }
                if let Some(packager) = &self.packager {
                    packager.shutdown();
                }
            }
        }

        let packager = self.context.cmaf_packager.clone();
        let owns_packager_shutdown = self.owns_packager_shutdown;
        let observe_writes = self.context.observability.is_active();
        let mut discovery = self.context.protocols_info.clone();
        let ws_tasks = WsTasks::default();
        let app = Self::router_with_capacity(self.context, self.capacity, Some(ws_tasks.clone()));
        // The first pending poll acknowledges takeover to the host. It can
        // publish the complete endpoint snapshot only after all drivers agree.
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            published = discovery.wait_for(ServerProtocolsInfo::has_http_media) => drop(published?),
        }
        drop(discovery);
        let shutdown_bridge = owns_packager_shutdown.then(|| {
            let shutdown = shutdown.clone();
            let packager = packager.clone();
            tokio::spawn(async move {
                shutdown.cancelled().await;
                packager.shutdown();
            })
        });
        let _packager_guard = PackagerShutdownGuard {
            packager: owns_packager_shutdown.then(|| packager.clone()),
            bridge_abort: shutdown_bridge.as_ref().map(|h| h.abort_handle()),
        };
        let tls = self.tls;
        let tls_failures = Arc::new(std::sync::Mutex::new(FailureCount::default()));
        let serve_result =
            server_utils::tcp::serve_tcp(self.listener, shutdown, move |socket, peer, stop| {
                let app = app.clone();
                let tls = tls.clone();
                let tls_failures = tls_failures.clone();
                async move {
                    match tls {
                        Some(acceptor) => match acceptor.accept(socket, &stop).await {
                            Ok(tls_stream) => {
                                let is_h2 = tls_stream.negotiated_alpn() == Some(b"h2");
                                Self::serve_h1_or_h2(
                                    tls_stream,
                                    is_h2,
                                    peer,
                                    app,
                                    stop,
                                    observe_writes,
                                )
                                .await;
                            }
                            Err(server_utils::tls::ServerTlsError::Cancelled) => {}
                            Err(error) => {
                                let count = tls_failures
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .record();
                                if let Some(count) = count {
                                    log_failure!(
                                        DEBUG,
                                        "https.handshake",
                                        &error,
                                        error.diagnostic_or("tls.handshake"),
                                        "HTTPS handshake failed",
                                        count = count
                                    );
                                }
                            }
                        },
                        None => {
                            Self::serve_h1_or_h2(socket, false, peer, app, stop, observe_writes)
                                .await;
                        }
                    }
                }
            })
            .await;
        if let Some(shutdown_bridge) = shutdown_bridge {
            shutdown_bridge.abort();
            if let Err(error) = shutdown_bridge.await {
                yams_diagnostics::log_task_exit!("http.shutdown_bridge", &error);
            }
        }
        if owns_packager_shutdown {
            packager.shutdown_and_wait().await;
        }
        ws_tasks
            .shutdown_and_wait(std::time::Duration::from_secs(5))
            .await;
        serve_result?;
        Ok(())
    }
}

async fn media_response(
    axum::Extension(delivery): axum::Extension<ListenerDelivery>,
    axum::extract::State(ctx): axum::extract::State<HttpServerContext>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use tracing::Instrument;

    let Some(route) = req.extensions().get::<axum::extract::MatchedPath>() else {
        return next.run(req).await;
    };
    let route = route.as_str();
    let protocol = Protocol::from_route(route);
    let media = protocol.is_some() || route.starts_with("/webrtc/");
    if !media && !route.starts_with("/debug/") {
        return next.run(req).await;
    }

    let preflight = req.method() == Method::OPTIONS;
    let signaling = if ctx.observability.is_active() {
        routes::observability::PendingSignaling::begin(req.method(), route)
    } else {
        None
    };
    // Extension methods are arbitrary peer input. Keep span names bounded.
    let method = match *req.method() {
        Method::GET
        | Method::POST
        | Method::PUT
        | Method::PATCH
        | Method::DELETE
        | Method::HEAD
        | Method::OPTIONS
        | Method::CONNECT
        | Method::TRACE => req.method().as_str(),
        _ => "_OTHER",
    };
    let started = std::time::Instant::now();
    let shutdown = req.extensions().get::<CancellationToken>().cloned();
    let span = tracing::info_span!(
        target: "yams.span",
        "http.request",
        "otel.name" = %format_args!("{method} {route}"),
        "http.method" = %method,
        "http.route" = %route,
        "http.status_code" = tracing::field::Empty,
    );
    let pending = protocol
        .filter(|_| !preflight && ctx.observability.is_active())
        .map(|p| {
            let dash_asset =
                (p == Protocol::Dash).then(|| routes::media::classify_dash_asset(req.uri().path()));
            let request = PendingRequest::new(p, delivery.for_protocol(p), dash_asset);
            if let Some(window) = request.window() {
                req.extensions_mut().insert(window);
            }
            request
        });
    let mut resp = next.run(req).instrument(span.clone()).await;
    span.record("http.status_code", resp.status().as_u16() as i64);
    if let Some(request) = signaling {
        request.on_status(resp.status());
    }
    if let Some(request) = pending {
        if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let _ = request.on_status(resp.status());
        } else {
            resp = span.in_scope(|| egress::observe_response(resp, request, started, shutdown));
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{Duration, timeout},
    };

    use super::*;
    #[tokio::test]
    async fn eof_and_errors_return_stream_capacity_before_body_drop() {
        use axum::{Router, body::Body, http::Request};
        use http_body::Body as _;
        use std::future::poll_fn;
        use tower::ServiceExt;

        for fail in [false, true] {
            let limits = Capacity::new(1, 1);
            let app = Router::new()
                .route(
                    "/fmp4/v1/{app}/{stream}",
                    get(move || async move {
                        let item = fail.then(|| {
                            Err::<axum::body::Bytes, _>(std::io::Error::other("mux failed"))
                        });
                        Body::from_stream(futures::stream::iter(item))
                    }),
                )
                .route_layer(axum::middleware::from_fn_with_state(
                    limits.clone(),
                    limit_request,
                ));
            let request = Request::get("/fmp4/v1/live/test.mp4")
                .body(Body::empty())
                .unwrap();
            let mut body = app.oneshot(request).await.unwrap().into_body();
            assert_eq!(limits.streams.available_permits(), 0);
            let end = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
            assert!(if fail {
                matches!(end, Some(Err(_)))
            } else {
                end.is_none()
            });
            assert_eq!(limits.streams.available_permits(), 1);
            assert!(body.is_end_stream());
            assert!(
                poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                    .await
                    .is_none()
            );
            drop(body);
            assert_eq!(limits.streams.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn hello_probe_accepts_empty_and_optional_query_strings() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let center = stream_center::stream_center::StreamCenter::new();
        let ctx = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            None,
            AdmissionService::local_development(),
        )
        .unwrap()
        .context;
        let router = HttpServer::build_router(ctx).layer(axum::Extension(
            axum::extract::ConnectInfo("127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap()),
        ));

        for uri in ["/rest/v1/hello", "/rest/v1/hello?ping=1"] {
            let resp = router
                .clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], b"hello", "{uri}");
        }
    }

    #[tokio::test]
    async fn disabled_signaling_and_management_admission_are_independent() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let center = stream_center::stream_center::StreamCenter::new();
        let service = AdmissionService::public_playback(vec![server_utils::auth::PlayIntent {
            stream: stream_types::StreamIdentifier::new("live".into(), "x".into()).unwrap(),
            options: Default::default(),
        }])
        .unwrap();
        let ctx = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            None,
            service,
        )
        .unwrap()
        .context;
        let router = HttpServer::build_router(ctx);
        for (method, path, expected) in [
            ("POST", "/webrtc/v1/whep/live/x", 404),
            ("OPTIONS", "/webrtc/v1/whip/live/x", 404),
            ("GET", "/rest/v1/events", 403),
            ("GET", "/rest/v1/relays", 403),
            ("GET", "/rest/v1/events/stream", 403),
            ("GET", "/rest/v1/node", 403),
            ("GET", "/rest/v1/node/watch", 403),
            ("GET", "/metrics", 403),
            ("GET", "/debug/pprof/profile", 403),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                router.clone().oneshot(req).await.unwrap().status(),
                expected,
                "{path}"
            );
        }
    }
    #[tokio::test]
    async fn unknown_http_method_is_not_exported_as_a_span_field() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        use tracing_subscriber::fmt::format::FmtSpan;

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_span_events(FmtSpan::NEW)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let center = stream_center::stream_center::StreamCenter::new();
        let server = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            None,
            AdmissionService::local_development(),
        )
        .unwrap();
        let app = HttpServer::build_router(server.context);
        let response = app
            .oneshot(
                Request::builder()
                    .method("PRIVATE_METHOD")
                    .uri("/fmp4/v1/live/PRIVATE_STREAM")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        let text = logs.contents();
        assert!(text.contains("_OTHER /fmp4/v1/{app}/{stream}"), "{text}");
        assert!(!text.contains("PRIVATE"), "{text}");
    }

    #[tokio::test(start_paused = true)]
    async fn signaling_counts_each_final_status_once_and_cancellations_separately() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let center = stream_center::stream_center::StreamCenter::new();
        let (signaling, mut dispatcher) = webrtc_signaling::server::channel();
        let ctx = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            Some(signaling),
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_observability(ObservabilityHub::with_defaults())
        .context;
        let router = HttpServer::router_with_capacity(ctx, Capacity::new(1, 1), None).layer(
            axum::Extension(axum::extract::ConnectInfo(
                "127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap(),
            )),
        );
        let send = |method: Method, path: &str, body: &'static str| {
            let ct = if path.ends_with("/layer") {
                "application/json"
            } else {
                "application/sdp"
            };
            router.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", ct)
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let whip = "/webrtc/v1/whip/live/PRIVATE";
        let whep = "/webrtc/v1/whep/live/PRIVATE";
        let resource = "/webrtc/v1/resource/PRIVATE";
        let layer = "/webrtc/v1/resource/PRIVATE/layer";
        let mut pending = Box::pin(send(Method::POST, whep, ""));
        let cmd = tokio::select! {
            _ = &mut pending => panic!("early response"),
            cmd = dispatcher.recv() => cmd.unwrap(),
        };
        assert_eq!(send(Method::POST, whip, "v=0").await.unwrap().status(), 503);
        drop(pending);
        drop(cmd);
        drop(dispatcher);
        for (method, path, data, status) in [
            (Method::POST, whip, "v=0", 503),
            (Method::POST, whep, "", 503),
            (Method::PATCH, resource, "v=0", 503),
            (Method::DELETE, resource, "", 503),
            (Method::PATCH, layer, r#"{"layer":"low"}"#, 503),
            (Method::DELETE, layer, "", 503),
            (Method::PATCH, layer, "{}", 400),
            (Method::OPTIONS, whep, "", 204),
        ] {
            assert_eq!(send(method, path, data).await.unwrap().status(), status);
        }
        let metrics = recorder.handle().render();
        let records: Vec<_> = metrics
            .lines()
            .filter(|line| line.starts_with("yams_webrtc_signaling_requests_total{"))
            .collect();
        for (endpoint, status, count) in [
            ("whip", 503, 2),
            ("whep", 503, 1),
            ("patch", 503, 1),
            ("delete", 503, 1),
            ("select_layer", 503, 1),
            ("reset_layer", 503, 1),
            ("select_layer", 400, 1),
        ] {
            assert!(
                records
                    .iter()
                    .any(|line| line.contains(&format!("endpoint=\"{endpoint}\""))
                        && line.contains(&format!("status=\"{status}\""))
                        && line.ends_with(&format!(" {count}"))),
                "{records:?}"
            );
        }
        assert_eq!(records.len(), 7, "{metrics}");
        assert!(
            metrics.contains(
                "yams_webrtc_signaling_cancelled_before_headers_total{endpoint=\"whep\"} 1"
            ),
            "{metrics}"
        );
        assert!(!metrics.contains("PRIVATE"));
    }

    #[tokio::test]
    async fn slow_open_shares_capacity_across_routes_and_leaves_deletion_available() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let center = stream_center::stream_center::StreamCenter::new();
        let (signaling, mut dispatcher) = webrtc_signaling::server::channel();
        let ctx = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            Some(signaling),
            AdmissionService::local_development(),
        )
        .unwrap()
        .context;
        let limits = Capacity::new(1, 1);
        let router = HttpServer::router_with_capacity(ctx, limits.clone(), None).layer(
            axum::Extension(axum::extract::ConnectInfo(
                "127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap(),
            )),
        );
        let available = limits.queries.available_permits();
        let buffered = router
            .clone()
            .oneshot(
                Request::get("/rest/v1/server-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(buffered.status().is_success());
        assert_eq!(
            limits.queries.available_permits(),
            available,
            "buffered response should release its request slot before body consumption"
        );
        drop(buffered);
        let send = |path: &str| {
            router
                .clone()
                .oneshot(Request::post(path).body(Body::empty()).unwrap())
        };
        let mut first = Box::pin(send("/webrtc/v1/whep/live/x"));
        let _pending =
            tokio::select! {_=&mut first=>panic!("early response"),c=dispatcher.recv()=>c.unwrap()};
        assert_eq!(send("/webrtc/v1/whip/live/x").await.unwrap().status(), 503);
        let delete = router.clone().oneshot(
            Request::delete("/webrtc/v1/resource/session")
                .body(Body::empty())
                .unwrap(),
        );
        let (result, ()) = tokio::join!(delete, async {
            let webrtc_signaling::server::Command::Delete(call) = dispatcher.recv().await.unwrap()
            else {
                panic!()
            };
            call.responder
                .send(Ok(webrtc_signaling::WebRtcDeleteSessionResponse {
                    deleted: true,
                }))
                .unwrap();
        });
        assert_eq!(result.unwrap().status(), 200);
        drop(first);
        assert_eq!(limits.opens.available_permits(), 1);
    }

    async fn starting_listener() -> (HttpServer, watch::Sender<ServerProtocolsInfo>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut initial =
            ServerProtocolsInfo::from_http_port(listener.local_addr().unwrap().port());
        initial.http.enabled = false;
        let (publish, discovery) = watch::channel(initial);
        let center = stream_center::stream_center::StreamCenter::new();
        let server = HttpServer::try_new(
            listener,
            center.handle(),
            None,
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_protocols_watch(discovery);
        (server, publish)
    }

    #[tokio::test]
    async fn http_startup_keeps_queued_requests_until_discovery_is_published() {
        let (server, publish) = starting_listener().await;
        let mut client = TcpStream::connect(server.listener.local_addr().unwrap())
            .await
            .unwrap();
        client
            .write_all(b"GET /rest/v1/server-info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let stop = CancellationToken::new();
        let task = tokio::spawn(server.run_until(stop.clone()));
        assert!(
            timeout(Duration::from_millis(100), client.read_u8())
                .await
                .is_err(),
            "HTTP replied before its owner published discovery"
        );
        publish.send_modify(|info| info.http.enabled = true);
        let mut response = String::new();
        timeout(Duration::from_secs(3), client.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 200"));
        let info: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            info["http_media"]["playback"],
            serde_json::json!(["httpflv", "httpfmp4", "hls", "dash", "hls-ts", "dash-isoff"])
        );
        assert_eq!(info["http_media"]["publish"], serde_json::json!(["cmaf"]));
        stop.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn http_startup_distinguishes_lost_discovery_from_requested_shutdown() {
        for cancelled in [false, true] {
            let (server, publish) = starting_listener().await;
            let addr = server.listener.local_addr().unwrap();
            let stop = CancellationToken::new();
            if cancelled {
                stop.cancel();
            }
            drop(publish);
            let result = timeout(Duration::from_secs(1), server.run_until(stop))
                .await
                .unwrap();
            if cancelled {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.reason().code(), "http.discovery_closed");
                assert!(yams_diagnostics::find_source::<watch::error::RecvError>(&error).is_some());
            }
            TcpListener::bind(addr).await.unwrap();
        }
    }

    #[tokio::test]
    async fn aborting_http_closes_active_sse_without_cancelling_siblings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let center = stream_center::stream_center::StreamCenter::new();
        // Keep the event source open independently of the HTTP server.
        let hub = ObservabilityHub::with_defaults();
        let server = HttpServer::try_new(
            listener,
            center.handle(),
            None,
            server_utils::auth::AdmissionService::local_development(),
        )
        .unwrap()
        .with_observability(hub.clone());
        assert_eq!(
            server.context.protocols_info.borrow().http.port,
            addr.port()
        );
        let parent = CancellationToken::new();
        let stop = parent.clone();
        let task = tokio::spawn(async move { server.run_until(stop).await });

        let mut sse = TcpStream::connect(addr).await.unwrap();
        sse.write_all(b"GET /rest/v1/events/stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut status = [0; 12];
        timeout(Duration::from_secs(3), sse.read_exact(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&status, b"HTTP/1.1 200");

        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(!parent.is_cancelled());
        timeout(Duration::from_secs(3), sse.read_to_end(&mut Vec::new()))
            .await
            .expect("SSE connection survived HTTP task cancellation")
            .unwrap();
    }

    #[tokio::test]
    async fn dash_finite_responses_release_stream_permits_while_chunked_cte_holds_lease() {
        use axum::{body::Body, http::Request};
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{
                AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat,
                SampleRate,
            },
            video::{
                VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig,
            },
        };
        use mp4_adapter::cmaf::CmafSegmenterConfig;
        use stream_center::{
            events::PublishRequest, gop::MediaFrame, stream_source::PublishProtocol,
        };
        use stream_types::StreamIdentifier;
        use tokio_util::bytes::Bytes;
        use tower::ServiceExt;

        let mut center = stream_center::stream_center::StreamCenter::new();
        let handle = center.handle();
        let center_task = tokio::spawn(async move { center.run().await.unwrap() });

        let packager = CmafPackagerManager::new(
            CmafPackagerConfig::builder()
                .segmenter(CmafSegmenterConfig {
                    min_segment_duration_ns: 300_000_000,
                    target_segment_duration_ns: 1_000_000_000,
                    part_target_duration_ns: 150_000_000,
                    ..Default::default()
                })
                .build()
                .unwrap(),
        );
        let ctx = HttpServerContext {
            protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
            moq_cert_hashes_getter: None,
            relays: None,
            node: None,
            playback: Default::default(),
            stream_center: handle.clone(),
            signaling: None,
            observability: ObservabilityHub::noop(),
            auth: AdmissionService::local_development(),
            client_ice_servers: Vec::new(),
            cmaf_packager: packager.clone(),
            vod_archive: None,
            httpfmp4_config: HttpFmp4SessionConfig::default(),
            httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
        };
        let limits = Capacity::new(1, 1);
        let router = HttpServer::router_with_capacity(ctx, limits.clone(), None).layer(
            axum::Extension(axum::extract::ConnectInfo(
                "127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap(),
            )),
        );

        let sid = StreamIdentifier::new("live".into(), "lease_dash".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
            .await
            .unwrap();
        pub_handle.ignore_control();

        let acfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
        let afmt = acfg.audio_format().unwrap();
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(Vp8VideoConfig {
                    width: Some(320),
                    height: Some(180),
                    ..Default::default()
                })),
                layer_id: None,
            })
            .await
            .unwrap();
        pub_handle
            .send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            })
            .await
            .unwrap();

        async fn send_pair(pub_handle: &stream_center::events::Publication, ts: u64, key: bool) {
            let vf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    if key {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(ts),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: crate::vp8_sample(key, (320, 180)),
                },
            };
            let af = MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::AAC,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts,
                ),
                payload: Bytes::from_static(&[0x21, 0x00, 0x49, 0x90]),
            };
            pub_handle.send(vf).await.unwrap();
            pub_handle.send(af).await.unwrap();
        }

        // Initial GOP starts `seg_0` with one part when `manifest.mpd` spawns the packager.
        send_pair(&pub_handle, 0, true).await;
        send_pair(&pub_handle, 200_000_000, false).await;

        let mpd_resp = router
            .clone()
            .oneshot(
                Request::get("/dash/v1/live/lease_dash/manifest.mpd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mpd_resp.status(), StatusCode::OK);
        assert_eq!(limits.streams.available_permits(), 1);
        let mpd_bytes = axum::body::to_bytes(mpd_resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let mpd =
            dash_formats::parser::parse_mpd(std::str::from_utf8(&mpd_bytes).unwrap()).unwrap();
        let base_url = mpd.periods[0].adaptation_sets[0].representations[0]
            .base_url
            .clone()
            .expect("expected instance BaseURL in manifest.mpd");
        assert!(base_url.starts_with("instances/") && base_url.ends_with('/'));

        // Next keyframe after `manifest.mpd` finalizes `seg_0` (`Complete`) and opens `seg_1` (`Chunked`).
        send_pair(&pub_handle, 500_000_000, true).await;
        send_pair(&pub_handle, 700_000_000, false).await;
        send_pair(&pub_handle, 850_000_000, false).await;

        let seg0_uri = format!("/dash/v1/live/lease_dash/{base_url}seg_0.m4s");
        let init_uri = format!("/dash/v1/live/lease_dash/{base_url}init.mp4");
        let seg1_uri = format!("/dash/v1/live/lease_dash/{base_url}seg_1.m4s");

        for _ in 0..50 {
            let check = router
                .clone()
                .oneshot(Request::get(&seg0_uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            if check.status() == StatusCode::OK && limits.streams.available_permits() == 1 {
                break;
            }
            drop(check);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let init_resp = router
            .clone()
            .oneshot(Request::get(&init_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        assert_eq!(limits.streams.available_permits(), 1);

        let complete_seg_resp = router
            .clone()
            .oneshot(Request::get(&seg0_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(complete_seg_resp.status(), StatusCode::OK);
        assert_eq!(
            limits.streams.available_permits(),
            1,
            "completed DASH segment must not hold stream slot"
        );
        drop((init_resp, complete_seg_resp));

        // Active chunked CTE segment (`seg_1.m4s`) holds the single stream slot until dropped.
        let cte_resp = router
            .clone()
            .oneshot(Request::get(&seg1_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(cte_resp.status(), StatusCode::OK);
        assert_eq!(
            limits.streams.available_permits(),
            0,
            "chunked LL-DASH CTE response must hold stream slot"
        );
        drop(cte_resp);
        assert_eq!(limits.streams.available_permits(), 1);

        pub_handle.close().await.unwrap();
        packager.shutdown_and_wait().await;
        center_task.abort();
    }

    #[tokio::test]
    async fn shared_capacity_is_enforced_across_http_and_h3_routers() {
        use axum::{Router, body::Body, http::Request};
        use tower::ServiceExt;

        let shared = Capacity::new(1, 1);
        let make_router = |cap: Capacity| {
            Router::new()
                .route(
                    "/fmp4/v1/{app}/{stream}",
                    get(|| async {
                        Body::from_stream(futures::stream::pending::<
                            Result<axum::body::Bytes, std::io::Error>,
                        >())
                    }),
                )
                .route_layer(axum::middleware::from_fn_with_state(cap, limit_request))
        };
        let r1 = make_router(shared.clone());
        let r2 = make_router(shared.clone());

        let resp1 = r1
            .oneshot(
                Request::get("/fmp4/v1/live/a.mp4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(shared.available_streams(), 0);

        let resp2 = r2
            .oneshot(
                Request::get("/fmp4/v1/live/a.mp4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);

        drop(resp1);
        assert_eq!(shared.available_streams(), 1);
    }

    #[tokio::test]
    async fn leased_body_reports_interrupted_transfer_on_shutdown() {
        use axum::body::Body;
        use http_body::Body as _;
        let body = Body::from_stream(futures::stream::pending::<
            Result<axum::body::Bytes, std::io::Error>,
        >());
        let sem = Arc::new(Semaphore::new(1));
        let permit = sem.clone().try_acquire_owned().unwrap();
        let stop = CancellationToken::new();
        let mut leased = LeasedBody {
            stream: Some((body, permit)),
            shutdown: Some(Box::pin(stop.clone().cancelled_owned())),
            fail_on_shutdown: true,
        };
        stop.cancel();
        let frame = futures::future::poll_fn(|cx| Pin::new(&mut leased).poll_frame(cx)).await;
        let err = frame
            .expect("expected error frame instead of clean EOF")
            .expect_err("expected InterruptedTransfer error");
        assert!(
            err.into_inner().is::<InterruptedTransfer>(),
            "expected InterruptedTransfer source"
        );
        assert_eq!(sem.available_permits(), 1);
    }

    #[tokio::test]
    async fn shared_vod_archive_is_served_by_both_http_and_https_routers() {
        use axum::{body::Body, http::Request};
        use std::num::NonZeroU64;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "yams-shared-vod-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct TempDirGuard(std::path::PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = TempDirGuard(dir.clone());
        let stream_dir = dir.join("live").join("demo");
        std::fs::create_dir_all(&stream_dir).unwrap();
        std::fs::write(
            stream_dir.join(crate::sessions::vod::VOD_ARCHIVE_FILENAME),
            b"0123456789abcdef",
        )
        .unwrap();

        let center = stream_center::stream_center::StreamCenter::new();
        let handle = center.handle();
        let listener_http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener_https = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let packager = CmafPackagerManager::default();
        let vod_cfg = crate::sessions::vod::VodArchiveConfig::try_new(
            dir.clone(),
            NonZeroU64::new(1024).unwrap(),
            NonZeroU64::new(4096).unwrap(),
            false,
        )
        .unwrap();
        let vod = Arc::new(crate::sessions::vod::VodArchiveManager::try_new(vod_cfg).unwrap());
        let http = HttpServer::try_new(
            listener_http,
            handle.clone(),
            None,
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_shared_cmaf_packager(packager.clone())
        .with_shared_vod_archive(vod.clone());
        let https = HttpServer::try_new(
            listener_https,
            handle,
            None,
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_shared_cmaf_packager(packager)
        .with_shared_vod_archive(vod);

        assert!(Arc::ptr_eq(
            http.context().vod_archive.as_ref().unwrap(),
            https.context().vod_archive.as_ref().unwrap()
        ));
        for ctx in [http.context().clone(), https.context().clone()] {
            let router =
                HttpServer::build_router(ctx).layer(axum::Extension(axum::extract::ConnectInfo(
                    "127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap(),
                )));
            let get = |file: &str| {
                router.clone().oneshot(
                    Request::get(format!("/vod/v1/live/demo/{file}"))
                        .body(Body::empty())
                        .unwrap(),
                )
            };
            assert_eq!(get("archive.cmfv").await.unwrap().status(), StatusCode::OK);

            // A missing name at the common component limit may still be legal
            // on this filesystem. Check the actual lookup before asserting 4xx.
            for len in [255, 256] {
                let file = "a".repeat(len);
                let error = stream_dir.join(&file).canonicalize().unwrap_err();
                let expected = match error.kind() {
                    std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                    std::io::ErrorKind::InvalidFilename => StatusCode::BAD_REQUEST,
                    other => panic!("unexpected lookup error for {len}-byte name: {other:?}"),
                };
                assert_eq!(get(&file).await.unwrap().status(), expected, "len={len}");
            }
        }
    }

    #[tokio::test]
    async fn ws_control_lane_is_isolated_from_http_control_and_101_metrics_are_not_cancelled() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let stats = Arc::new(delivery::DeliveryStats::default());
        let pending = PendingRequest::new(Protocol::Flv, Some(stats.clone()), None);
        assert!(pending.on_status(StatusCode::SWITCHING_PROTOCOLS).is_none());
        let snap = stats.snapshot(std::time::Instant::now());
        assert_eq!(snap.cancelled_before_headers, 0);
        assert_eq!(snap.request_errors, 0);

        let limits = Capacity {
            opens: Arc::new(Semaphore::new(1)),
            control: Arc::new(Semaphore::new(1)),
            ws_control: Arc::new(Semaphore::new(1)),
            delete: Arc::new(Semaphore::new(1)),
            streams: Arc::new(Semaphore::new(1)),
            node_watches: Arc::new(Semaphore::new(1)),
            ingest: Arc::new(Semaphore::new(1)),
            queries: Arc::new(Semaphore::new(1)),
            profile: Arc::new(Semaphore::new(1)),
        };
        let _ws_held = limits.ws_control.clone().try_acquire_owned().unwrap();
        assert_eq!(limits.control.available_permits(), 1);
        let app = axum::Router::new()
            .route(
                "/webrtc/v1/resource/{session_id}/ws",
                get(|| async { StatusCode::OK }),
            )
            .route(
                "/webrtc/v1/resource/{session_id}",
                patch(|| async { StatusCode::NO_CONTENT }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                limits.clone(),
                limit_request,
            ));
        // Exhausted ws_control returns 503 for /ws while HTTP PATCH control still succeeds!
        let ws_resp = app
            .clone()
            .oneshot(
                Request::get("/webrtc/v1/resource/sess-1/ws")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ws_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let patch_resp = app
            .oneshot(
                Request::patch("/webrtc/v1/resource/sess-1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn webrtc_ws_rejects_query_string_and_distinct_error_codes() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let center = stream_center::stream_center::StreamCenter::new();
        let (sig, _rx) = webrtc_signaling::server::channel();
        let mut ctx = HttpServer::try_new(
            TcpListener::bind("127.0.0.1:0").await.unwrap(),
            center.handle(),
            Some(sig),
            AdmissionService::local_development(),
        )
        .unwrap()
        .context;
        let _ = &mut ctx;
        let router = HttpServer::build_router(ctx).layer(axum::Extension(
            axum::extract::ConnectInfo("127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap()),
        ));
        let resp = router
            .oneshot(
                Request::get("/webrtc/v1/resource/sess-1/ws?token=abc")
                    .header("upgrade", "websocket")
                    .header("connection", "Upgrade")
                    .header("sec-websocket-version", "13")
                    .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
