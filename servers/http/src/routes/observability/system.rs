use axum::{
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use observability::{ObservabilityCapabilities, ObservabilityError};
use serde::{Deserialize, Serialize};
use yams_diagnostics::{Diagnostic, log_failure};

use crate::server::{
    HttpServerContext,
    delivery::{DeliverySnapshot, ListenerDelivery, Protocol},
};

use super::json_response;

/// `GET /metrics`
pub(crate) async fn serve_prometheus(State(ctx): State<HttpServerContext>) -> Response {
    match ctx.observability.render_prometheus() {
        Ok(Some(text)) => {
            let mut resp = (StatusCode::OK, text).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            );
            resp
        }
        Ok(None) => (StatusCode::NOT_FOUND, "prometheus exporter is disabled").into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "process metrics unavailable",
        )
            .into_response(),
    }
}

#[derive(Serialize)]
struct ServerInfoResponse {
    #[serde(flatten)]
    protocols: crate::config::ServerProtocolsInfo,
    capabilities: ObservabilityCapabilities,
    http_media: HttpMediaCapabilities,
}

/// Route availability, independent of the caller's playback grants.
#[derive(Serialize, Default)]
struct HttpMediaCapabilities {
    playback: Vec<&'static str>,
    publish: Vec<&'static str>,
}

fn refresh_moq_pins(ctx: &HttpServerContext, endpoint: &mut crate::config::MoqEndpointInfo) {
    if !endpoint.enabled {
        *endpoint = Default::default();
    } else if let Some(getter) = &ctx.moq_cert_hashes_getter {
        endpoint.cert_sha256_hashes = getter();
    }
}

/// Playback clients need just this transport endpoint, never monitoring URLs.
pub(crate) async fn serve_moq_endpoint(State(ctx): State<HttpServerContext>) -> Response {
    let mut endpoint = ctx.protocols_info.borrow().moq.clone();
    refresh_moq_pins(&ctx, &mut endpoint);
    endpoint.object_relay_port = None;
    let mut response = json_response(StatusCode::OK, endpoint);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// GET /rest/v1/server-info
pub(crate) async fn serve_server_info(State(ctx): State<HttpServerContext>) -> Response {
    let mut protocols = ctx.protocols_info.borrow().clone();
    refresh_moq_pins(&ctx, &mut protocols.moq);
    let mut http_media = HttpMediaCapabilities::default();
    if protocols.has_http_media() {
        http_media
            .playback
            .extend(Protocol::PLAYBACK.map(Protocol::name));
        http_media.publish.push("cmaf");
        if ctx.signaling.is_some() {
            http_media.playback.push("whep");
            http_media.publish.push("whip");
        }
    }
    json_response(
        StatusCode::OK,
        ServerInfoResponse {
            protocols,
            capabilities: ctx.observability.capabilities(),
            http_media,
        },
    )
}

/// `GET /rest/v1/system/cpu`
pub(crate) async fn serve_system_cpu(State(ctx): State<HttpServerContext>) -> Response {
    if !ctx.observability.is_active() {
        return json_response(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({ "enabled": false, "error": "CPU sampling is disabled for this instance" }),
        );
    }
    cpu_response(ctx.observability.sample_cpu())
}

fn cpu_response(
    sample: Result<Option<observability::CpuOverheadSnapshot>, std::sync::Arc<ObservabilityError>>,
) -> Response {
    match sample {
        Ok(Some(snap)) => json_response(StatusCode::OK, snap),
        Err(_) => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            serde_json::json!({ "enabled": true, "error": "CPU sample unavailable" }),
        ),
        Ok(None) => json_response(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({
                "enabled": false,
                "error": "cpu-stats feature is not enabled in this build",
                "hint": "cargo build --features cpu-profiling"
            }),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct CpuProfileQueryParams {
    pub seconds: Option<u64>,
    pub hz: Option<u32>,
    pub format: Option<String>,
}

/// `GET /debug/pprof/profile?seconds=5&hz=99&format=json|svg|folded`
pub(crate) async fn serve_cpu_profile(
    State(ctx): State<HttpServerContext>,
    Query(params): Query<CpuProfileQueryParams>,
) -> Response {
    let seconds = params.seconds.unwrap_or(5).clamp(1, 60);
    let hz = params.hz.unwrap_or(99).clamp(19, 999);
    let fmt = params
        .format
        .as_deref()
        .unwrap_or("json")
        .to_ascii_lowercase();

    match ctx.observability.capture_cpu_profile(seconds, hz).await {
        Ok(report) => match fmt.as_str() {
            "svg" | "flamegraph" => {
                let body = if report.idle {
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"600\" height=\"80\"><rect width=\"100%\" height=\"100%\" fill=\"#09090b\"/><text x=\"20\" y=\"45\" fill=\"#a1a1aa\" font-family=\"monospace\" font-size=\"13\">0 active CPU samples captured (server idle during window)</text></svg>".to_owned()
                } else {
                    report.flamegraph_svg
                };
                let mut resp = (StatusCode::OK, body).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("image/svg+xml; charset=utf-8"),
                );
                resp
            }
            "folded" | "collapsed" => {
                let mut resp = (StatusCode::OK, report.folded_stacks).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                resp
            }
            "firefox" | "fxprof" => match report.firefox_profile {
                Some(fx_json) => json_response(StatusCode::OK, fx_json),
                None => json_response(
                    StatusCode::OK,
                    serde_json::json!({ "idle": true, "total_samples": 0 }),
                ),
            },
            _ => json_response(StatusCode::OK, report),
        },
        Err(ObservabilityError::ProfilingDisabled) if !ctx.observability.is_active() => {
            json_response(
                StatusCode::NOT_IMPLEMENTED,
                serde_json::json!({ "enabled": false, "error": "CPU profiling is disabled for this instance" }),
            )
        }
        Err(ObservabilityError::ProfilingDisabled) => json_response(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({
                "enabled": false,
                "error": "cpu-profiling feature is not enabled in this build",
                "hint": "RUSTFLAGS=\"-C force-frame-pointers=yes\" cargo run --bin yam_server --features cpu-profiling -- --config config/config.example.ini"
            }),
        ),
        Err(ObservabilityError::ProfilingBusy) => json_response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "busy": true,
                "error": "another CPU profile capture is currently running"
            }),
        ),
        Err(err) => {
            log_failure!(
                ERROR,
                "http.cpu_profile",
                &err,
                err.diagnostic_or("profile.capture_failed"),
                "CPU profile capture failed",
                seconds = seconds,
                hz = hz
            );
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({ "error": "CPU profile capture failed" }),
            )
        }
    }
}

/// `GET /rest/v1/overview`
pub(crate) async fn serve_overview(
    State(ctx): State<HttpServerContext>,
    axum::Extension(delivery): axum::Extension<ListenerDelivery>,
) -> Response {
    #[derive(Serialize)]
    struct Overview {
        #[serde(flatten)]
        report: observability::OverviewReport,
        #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        http_delivery: std::collections::BTreeMap<&'static str, DeliverySnapshot>,
    }
    json_response(
        StatusCode::OK,
        Overview {
            report: ctx.observability.overview(),
            http_delivery: delivery.snapshot(),
        },
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cpu_read_failure_is_distinct_from_disabled_and_keeps_details_private() {
        assert_eq!(cpu_response(Ok(None)).status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            cpu_response(Ok(Some(Default::default()))).status(),
            StatusCode::OK
        );
        let error = std::io::Error::other("PRIVATE");
        let response = cpu_response(Err(std::sync::Arc::new(ObservabilityError::CpuUsage(
            yams_diagnostics::ContextError::new(error),
        ))));
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"enabled": true, "error": "CPU sample unavailable"})
        );
    }
}
