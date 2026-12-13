//! HTTP observability & runtime introspection endpoints:
//! - `GET /metrics` (Prometheus OpenMetrics text)
//! - `GET /rest/v1/server-info` (includes build-time `capabilities`)
//! - `GET /rest/v1/overview` (includes live `cpu` snapshot when `cpu-stats` enabled)
//! - `GET /rest/v1/system/cpu`
//! - `GET /debug/pprof/profile?seconds=5&hz=99&format=json|svg|folded`
//! - `GET /rest/v1/streams` & `GET /rest/v1/streams/{app}/{stream}`
//! - `GET /rest/v1/sessions` & `GET /rest/v1/sessions/{session_id}`
//! - `GET /rest/v1/events` & `GET /rest/v1/events/stream` (SSE)

mod entities;
mod events;
mod signaling;
mod system;

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

pub(crate) use entities::{get_session, get_stream, list_sessions, list_streams};
pub(crate) use events::{list_events, stream_events};
pub(crate) use signaling::WebRtcSignalingObs;
pub(crate) use system::{
    serve_cpu_profile, serve_overview, serve_prometheus, serve_server_info, serve_system_cpu,
};

fn apply_obs_cors(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization"),
    );
}

fn json_with_cors<T: serde::Serialize>(status: StatusCode, body: T) -> Response {
    let mut resp = (status, Json(body)).into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}

pub(crate) async fn cors_preflight() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    apply_obs_cors(resp.headers_mut());
    resp
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use observability::ObservabilityHub;
    use server_utils::service_bus::ServiceBus;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
    };
    use tracing_subscriber::layer::SubscriberExt;

    use crate::{
        config::{HttpServerConfig, ProtocolEndpointInfo, ServerProtocolsInfo},
        server::HttpServer,
    };

    #[tokio::test]
    async fn server_info_and_sse_event_stream_work() {
        let (hub, layer) = ObservabilityHub::with_defaults();
        let subscriber = tracing_subscriber::registry().with(layer);
        let _guard = tracing::subscriber::set_default(subscriber);

        let center = stream_center::stream_center::StreamCenter::new();
        let cfg = HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            workers: 1,
        };
        let info = ServerProtocolsInfo {
            version: "0.1.0".to_owned(),
            http: ProtocolEndpointInfo {
                enabled: true,
                port: 8000,
            },
            rtmp: ProtocolEndpointInfo {
                enabled: true,
                port: 1935,
            },
            rtsp: ProtocolEndpointInfo {
                enabled: true,
                port: 8554,
            },
            webrtc_udp: ProtocolEndpointInfo {
                enabled: true,
                port: 8000,
            },
            moq: Default::default(),
            monitoring: None,
        };
        let server = HttpServer::new(cfg, center.handle(), ServiceBus::new())
            .with_protocols_info(info)
            .with_observability(hub);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = server.serve_with_listener(listener).await;
        });

        // 1. Verify GET /rest/v1/server-info
        let mut sock = TcpStream::connect(addr).await.unwrap();
        sock.write_all(
            b"GET /rest/v1/server-info HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        let mut raw = String::new();
        sock.read_to_string(&mut raw).await.unwrap();
        assert!(raw.contains("200 OK"), "unexpected response: {raw}");
        assert!(raw.contains("\"port\":1935"));
        assert!(raw.contains("\"port\":8554"));

        // 2. Verify GET /rest/v1/events/stream?stream=live/cam1 SSE push
        let sse_sock = TcpStream::connect(addr).await.unwrap();
        let (rd, mut wr) = sse_sock.into_split();
        wr.write_all(
            b"GET /rest/v1/events/stream?stream=live/cam1 HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
        )
        .await
        .unwrap();

        let mut reader = BufReader::new(rd);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert!(status_line.contains("200 OK"), "status: {status_line}");

        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }

        observability::obs_event!(
            info,
            stream = "live/other",
            domain = "rtmp",
            kind = "rtmp.publish_started",
        );
        observability::obs_event!(
            info,
            stream = "live/cam1",
            domain = "rtmp",
            kind = "rtmp.publish_started",
        );

        let mut sse_chunk = String::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                sse_chunk.push_str(&line);
                if sse_chunk.contains("rtmp.publish_started") {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for SSE event");

        assert!(sse_chunk.contains("event: yams_event"));
        assert!(sse_chunk.contains("\"stream\":\"live/cam1\""));
        assert!(!sse_chunk.contains("live/other"));
    }
}
