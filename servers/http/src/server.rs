use axum::{
    http::{HeaderValue, Method, StatusCode, header},
    routing::{delete, get, patch, post},
};
use futures::StreamExt;
use observability::ObservabilityHub;
use server_utils::{
    auth::{SharedAuthMiddleware, noop_auth_middleware},
    contracts::webrtc::IceServerConfig,
    service_bus::ServiceBus,
};
use stream_center::stream_center::StreamCenterHandle;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{DynamicCertHashesGetter, HttpServerConfig, ServerProtocolsInfo},
    errors::{HttpServerError, HttpServerResult},
    routes,
    sessions::httpflv::obs::HttpFlvSessionObs,
};

#[derive(Clone)]
pub struct HttpServerContext {
    pub config: HttpServerConfig,
    pub protocols_info: watch::Receiver<ServerProtocolsInfo>,
    pub moq_cert_hashes_getter: Option<DynamicCertHashesGetter>,
    pub stream_center: StreamCenterHandle,
    pub service_bus: ServiceBus,
    pub observability: ObservabilityHub,
    pub auth: SharedAuthMiddleware,
    pub ice_servers: Vec<IceServerConfig>,
}

pub struct HttpServer {
    context: HttpServerContext,
}

impl HttpServer {
    pub fn new(
        config: HttpServerConfig,
        stream_center: StreamCenterHandle,
        service_bus: ServiceBus,
    ) -> Self {
        let protocols_info = ServerProtocolsInfo::from_http_port(config.port);
        Self {
            context: HttpServerContext {
                config,
                protocols_info: watch::channel(protocols_info).1,
                moq_cert_hashes_getter: None,
                stream_center,
                service_bus,
                observability: ObservabilityHub::noop(),
                auth: noop_auth_middleware(),
                ice_servers: Vec::new(),
            },
        }
    }

    pub fn with_observability(mut self, observability: ObservabilityHub) -> Self {
        self.context.observability = observability;
        self
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.context.auth = auth;
        self
    }

    pub fn with_ice_servers(mut self, ice_servers: Vec<IceServerConfig>) -> Self {
        self.context.ice_servers = ice_servers;
        self
    }

    pub fn with_protocols_info(self, protocols_info: ServerProtocolsInfo) -> Self {
        self.with_protocols_watch(watch::channel(protocols_info).1)
    }

    pub fn with_protocols_watch(
        mut self,
        protocols_info: watch::Receiver<ServerProtocolsInfo>,
    ) -> Self {
        self.context.protocols_info = protocols_info;
        self
    }

    pub fn with_moq_cert_hashes_getter(mut self, getter: DynamicCertHashesGetter) -> Self {
        self.context.moq_cert_hashes_getter = Some(getter);
        self
    }

    pub fn build_router(context: HttpServerContext) -> axum::Router {
        axum::Router::new()
            .route("/rest/v1/hello", get(routes::hello::hello))
            .route(
                "/metrics",
                get(routes::observability::serve_prometheus)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/server-info",
                get(routes::observability::serve_server_info)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/overview",
                get(routes::observability::serve_overview)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/system/cpu",
                get(routes::observability::serve_system_cpu)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/debug/pprof/profile",
                get(routes::observability::serve_cpu_profile)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/streams",
                get(routes::observability::list_streams)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/streams/{app}/{stream}",
                get(routes::observability::get_stream)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/sessions",
                get(routes::observability::list_sessions)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/sessions/{session_id}",
                get(routes::observability::get_session)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/events",
                get(routes::observability::list_events)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/rest/v1/events/stream",
                get(routes::observability::stream_events)
                    .options(routes::observability::cors_preflight),
            )
            .route(
                "/live_stream/v1/{app}/{stream}",
                get(routes::httpflv::serve).options(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/webrtc/v1/whip/{app}/{stream}",
                post(routes::whip::serve).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whep/{app}/{stream}",
                post(routes::whep::serve).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/resource/{session_id}",
                delete(routes::whip::delete_resource)
                    .patch(routes::whip::patch_resource)
                    .options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/resource/{session_id}/layer",
                patch(routes::whep::select_layer)
                    .delete(routes::whep::reset_layer)
                    .options(routes::whip::cors_preflight),
            )
            .layer(axum::middleware::from_fn(media_response))
            .with_state(context)
    }

    pub async fn run(&mut self) -> HttpServerResult<()> {
        let listener =
            tokio::net::TcpListener::bind((self.context.config.address, self.context.config.port))
                .await
                .map_err(|err| {
                    HttpServerError::InternalError(format!("HTTP bind failed: {err}"))
                })?;
        self.serve_with_listener(listener).await
    }

    pub async fn serve_with_listener(
        &self,
        listener: tokio::net::TcpListener,
    ) -> HttpServerResult<()> {
        self.serve_until(listener, CancellationToken::new()).await
    }

    pub async fn serve_until(
        &self,
        listener: tokio::net::TcpListener,
        shutdown: CancellationToken,
    ) -> HttpServerResult<()> {
        // Axum spawns its own connection tasks. Wake them even if this future is aborted,
        // without cancelling sibling services that share the parent token.
        let shutdown = shutdown.child_token();
        let _cancel_on_drop = shutdown.clone().drop_guard();
        let stop_streams = shutdown.clone();
        // Graceful HTTP shutdown otherwise waits forever for live FLV and SSE responses.
        let app = Self::build_router(self.context.clone()).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let stop = stop_streams.clone();
                async move {
                    let streaming = req.uri().path().starts_with("/live_stream/")
                        || req.uri().path() == "/rest/v1/events/stream";
                    let response = tokio::select! {
                        response = next.run(req) => response,
                        _ = stop.cancelled() => {
                            return axum::response::Response::builder()
                                .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                                .body(axum::body::Body::empty())
                                .expect("static shutdown response");
                        }
                    };
                    if streaming {
                        response.map(|body| {
                            axum::body::Body::from_stream(
                                body.into_data_stream().take_until(stop.cancelled_owned()),
                            )
                        })
                    } else {
                        response
                    }
                }
            },
        ));
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await
        .map_err(|err| HttpServerError::InternalError(format!("HTTP serve failed: {err}")))
    }
}

async fn media_response(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use tracing::Instrument;

    let Some(route) = req.extensions().get::<axum::extract::MatchedPath>() else {
        return next.run(req).await;
    };
    let route = route.as_str();
    let flv = route.starts_with("/live_stream/");
    let media = flv || route.starts_with("/webrtc/");
    if !media && !route.starts_with("/debug/") {
        return next.run(req).await;
    }

    let preflight = req.method() == Method::OPTIONS;
    let span = tracing::info_span!(
        target: "http_server.otlp",
        "http.request",
        "otel.name" = %format_args!("{} {}", req.method(), route),
        "http.method" = %req.method(),
        "http.route" = %route,
        "http.status_code" = tracing::field::Empty,
    );
    let mut resp = next.run(req).instrument(span.clone()).await;
    span.record("http.status_code", resp.status().as_u16() as i64);
    if flv && !preflight {
        HttpFlvSessionObs::on_request_status(resp.status());
    }
    if media {
        let headers = resp.headers_mut();
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(if flv {
                "GET, OPTIONS"
            } else {
                "POST, DELETE, PATCH, OPTIONS"
            }),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type, Authorization, If-Match"),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Location, ETag, Link, WWW-Authenticate"),
        );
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
    async fn aborting_http_closes_active_sse_without_cancelling_siblings() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = HttpServerConfig {
            address: addr.ip(),
            port: addr.port(),
            workers: 1,
        };
        let center = stream_center::stream_center::StreamCenter::new();
        // Keep the event source open independently of the HTTP server.
        let (hub, _layer) = ObservabilityHub::with_defaults();
        let server = HttpServer::new(config, center.handle(), ServiceBus::new())
            .with_observability(hub.clone());
        let parent = CancellationToken::new();
        let stop = parent.clone();
        let task = tokio::spawn(async move { server.serve_until(listener, stop).await });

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
}
