use std::collections::HashMap;

use axum::{
    extract::{Query, Request, State},
    http::{Method, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, options, post},
};
use observability::ObservabilityHub;
use server_utils::{
    auth::{
        AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest, SharedAuthMiddleware,
        noop_auth_middleware,
    },
    contracts::webrtc::IceServerConfig,
    service_bus::ServiceBus,
};
use stream_center::events::StreamCenterEvent;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{DynamicCertHashesGetter, HttpServerConfig, ServerProtocolsInfo},
    errors::{HttpServerError, HttpServerResult},
    routes,
};

#[derive(Clone)]
pub struct HttpServerContext {
    pub config: HttpServerConfig,
    pub protocols_info: ServerProtocolsInfo,
    pub moq_cert_hashes_getter: Option<DynamicCertHashesGetter>,
    pub stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    pub service_bus: ServiceBus,
    pub observability: ObservabilityHub,
    pub auth: SharedAuthMiddleware,
    pub ice_servers: Vec<IceServerConfig>,
}

pub struct HttpServer {
    context: HttpServerContext,
    listener: Option<tokio::net::TcpListener>,
    shutdown: CancellationToken,
}

impl HttpServer {
    pub fn new(
        config: HttpServerConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
        service_bus: ServiceBus,
    ) -> Self {
        let protocols_info = ServerProtocolsInfo::from_http_port(config.port);
        Self {
            context: HttpServerContext {
                config,
                protocols_info,
                moq_cert_hashes_getter: None,
                stream_center_event_sender,
                service_bus,
                observability: ObservabilityHub::noop(),
                auth: noop_auth_middleware(),
                ice_servers: Vec::new(),
            },
            listener: None,
            shutdown: CancellationToken::new(),
        }
    }

    pub fn with_listener(mut self, listener: tokio::net::TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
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

    pub fn with_protocols_info(mut self, protocols_info: ServerProtocolsInfo) -> Self {
        self.context.protocols_info = protocols_info;
        self
    }

    pub fn with_moq_cert_hashes_getter(mut self, getter: DynamicCertHashesGetter) -> Self {
        self.context.moq_cert_hashes_getter = Some(getter);
        self
    }

    pub fn build_router(context: HttpServerContext) -> axum::Router {
        let rest_router = axum::Router::new()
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
            .layer(axum::middleware::from_fn_with_state(
                context.clone(),
                rest_api_auth_middleware,
            ));

        axum::Router::new()
            .merge(rest_router)
            .route(
                "/live_stream/v1/{app}/{stream}",
                get(routes::httpflv::serve),
            )
            .route(
                "/webrtc/v1/whip",
                post(routes::whip::serve_query).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whip/{app}/{stream}",
                post(routes::whip::serve_path).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whep",
                post(routes::whep::serve_query).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/whep/{app}/{stream}",
                post(routes::whep::serve_path).options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/resource/{session_id}",
                delete(routes::whip::delete_resource)
                    .patch(routes::whip::patch_resource)
                    .options(routes::whip::cors_preflight),
            )
            .route(
                "/webrtc/v1/resource/{session_id}/layer",
                post(routes::whep::select_layer)
                    .patch(routes::whep::select_layer)
                    .delete(routes::whep::reset_layer)
                    .options(routes::whip::cors_preflight),
            )
            .route("/webrtc/v1/{*path}", options(routes::whip::cors_preflight))
            .layer(axum::middleware::from_fn(trace_signaling_http_requests))
            .with_state(context)
    }

    pub async fn bind(&mut self) -> HttpServerResult<std::net::SocketAddr> {
        if let Some(ref listener) = self.listener {
            return Ok(listener.local_addr()?);
        }
        let listener =
            tokio::net::TcpListener::bind((self.context.config.address, self.context.config.port))
                .await?;
        let addr = listener.local_addr()?;
        self.listener = Some(listener);
        Ok(addr)
    }

    pub async fn run(mut self) -> HttpServerResult<()> {
        tracing::info!("http server is running, config: {:?}", self.context.config);
        let listener = match self.listener.take() {
            Some(l) => l,
            None => {
                tokio::net::TcpListener::bind((
                    self.context.config.address,
                    self.context.config.port,
                ))
                .await?
            }
        };
        let app = Self::build_router(self.context.clone());
        axum::serve(listener, app)
            .with_graceful_shutdown(self.shutdown.cancelled_owned())
            .await
            .map_err(|err| {
                tracing::error!("http server exit with err: {:?}", err);
                HttpServerError::Io(err)
            })?;
        tracing::info!(
            "http server exited gracefully, config: {:?}",
            self.context.config
        );
        Ok(())
    }
}

async fn trace_signaling_http_requests(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use tracing::Instrument;

    let path = req.uri().path();
    let is_traced = path.starts_with("/webrtc/")
        || path.starts_with("/live_stream/")
        || path.starts_with("/debug/");
    if !is_traced || req.method() == axum::http::Method::OPTIONS {
        return next.run(req).await;
    }

    let method = req.method().as_str().to_owned();
    let path_owned = path.to_owned();
    let traceparent = req
        .headers()
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();

    // Extract `app/stream` from `/webrtc/v1/whip/{app}/{stream}` or `/live_stream/v1/{app}/{stream}`
    let segs: Vec<&str> = path_owned.trim_start_matches('/').split('/').collect();
    let stream_attr = if segs.len() >= 5 && (segs[0] == "webrtc" || segs[0] == "live_stream") {
        format!("{}/{}", segs[3], segs[4].trim_end_matches(".flv"))
    } else if segs.len() >= 4 && segs[0] == "live_stream" {
        format!("{}/{}", segs[2], segs[3].trim_end_matches(".flv"))
    } else {
        String::new()
    };

    let span_name = format!("{method} {path_owned}");
    let span = tracing::info_span!(
        target: "http_server.otlp",
        "http.request",
        "otel.name" = %span_name,
        "http.method" = %method,
        "http.target" = %path_owned,
        "stream" = %stream_attr,
        "traceparent" = %traceparent,
        "http.status_code" = tracing::field::Empty,
    );

    let resp = next.run(req).instrument(span.clone()).await;
    span.record("http.status_code", resp.status().as_u16() as i64);
    resp
}

async fn rest_api_auth_middleware(
    State(ctx): State<HttpServerContext>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let query_params = Query::<HashMap<String, String>>::try_from_uri(req.uri())
        .map(|q| q.0)
        .unwrap_or_default();
    let credential = AuthCredential::from_header_or_query(auth_header, &query_params);
    let auth_req = AuthRequest::new(AuthProtocol::HttpRest, AuthAction::Inspect)
        .with_resource_id(req.uri().path().to_owned())
        .with_credential(credential)
        .with_query_params(query_params);

    match ctx.auth.authenticate(&auth_req).await {
        AuthDecision::Allow => next.run(req).await,
        AuthDecision::Unauthorized { reason, challenge } => {
            HttpServerError::Unauthorized { reason, challenge }.into_response()
        }
        AuthDecision::Forbidden { reason } => HttpServerError::Forbidden(reason).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use server_utils::auth::BearerTokenAuthMiddleware;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    async fn send_http_request(addr: std::net::SocketAddr, raw_req: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn rest_api_auth_middleware_protects_rest_metrics_and_pprof() {
        let (sc_tx, _sc_rx) = mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let srv = HttpServer::new(
            HttpServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: addr.port(),
                workers: 1,
            },
            sc_tx,
            ServiceBus::new(),
        )
        .with_auth(BearerTokenAuthMiddleware::shared(["top-secret".to_owned()]));

        let task = tokio::spawn(async move {
            let _ = srv.with_listener(listener).run().await;
        });

        for path in [
            "/metrics",
            "/rest/v1/overview",
            "/rest/v1/streams",
            "/debug/pprof/profile?seconds=1&hz=10",
            "/rest/v1/hello",
        ] {
            let unauth_resp = send_http_request(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(
                unauth_resp.starts_with("HTTP/1.1 401 Unauthorized"),
                "expected 401 for unauthenticated {path}, got: {unauth_resp}"
            );
        }

        // CORS preflight OPTIONS must remain allowed without credentials.
        let options_resp = send_http_request(
            addr,
            "OPTIONS /rest/v1/overview HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            options_resp.starts_with("HTTP/1.1 200") || options_resp.starts_with("HTTP/1.1 204"),
            "expected OPTIONS preflight success, got: {options_resp}"
        );

        // Authorized via Bearer header and via ?token= query param.
        for req in [
            "GET /rest/v1/overview HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer top-secret\r\nConnection: close\r\n\r\n",
            "GET /metrics?token=top-secret HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        ] {
            let ok_resp = send_http_request(addr, req).await;
            assert!(
                ok_resp.starts_with("HTTP/1.1 200 OK"),
                "expected 200 OK for authorized request, got: {ok_resp}"
            );
        }

        task.abort();
    }
}
