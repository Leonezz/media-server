use axum::{
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use observability::{ObservabilityCapabilities, ObservabilityError};
use serde::{Deserialize, Serialize};

use crate::server::HttpServerContext;

use super::{apply_obs_cors, json_with_cors};

/// `GET /metrics`
pub(crate) async fn serve_prometheus(State(ctx): State<HttpServerContext>) -> Response {
    match ctx.observability.render_prometheus() {
        Some(text) => {
            let mut resp = (StatusCode::OK, text).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
            );
            apply_obs_cors(resp.headers_mut());
            resp
        }
        None => {
            let mut resp = (
                StatusCode::NOT_FOUND,
                "prometheus exporter is not enabled in this build",
            )
                .into_response();
            apply_obs_cors(resp.headers_mut());
            resp
        }
    }
}

#[derive(Serialize)]
struct ServerInfoResponse {
    #[serde(flatten)]
    protocols: crate::config::ServerProtocolsInfo,
    capabilities: ObservabilityCapabilities,
}

/// `GET /rest/v1/server-info`
pub(crate) async fn serve_server_info(State(ctx): State<HttpServerContext>) -> Response {
    let mut protocols = ctx.protocols_info.borrow().clone();
    if let Some(getter) = &ctx.moq_cert_hashes_getter {
        protocols.moq.cert_sha256_hashes = getter();
    }
    json_with_cors(
        StatusCode::OK,
        ServerInfoResponse {
            protocols,
            capabilities: ctx.observability.capabilities(),
        },
    )
}

/// `GET /rest/v1/system/cpu`
pub(crate) async fn serve_system_cpu(State(ctx): State<HttpServerContext>) -> Response {
    match ctx.observability.sample_cpu() {
        Some(snap) => json_with_cors(StatusCode::OK, snap),
        None => json_with_cors(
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
                let body = if report.flamegraph_svg.is_empty() {
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"600\" height=\"80\"><rect width=\"100%\" height=\"100%\" fill=\"#09090b\"/><text x=\"20\" y=\"45\" fill=\"#a1a1aa\" font-family=\"monospace\" font-size=\"13\">0 active CPU samples captured (server idle during window)</text></svg>".to_owned()
                } else {
                    report.flamegraph_svg
                };
                let mut resp = (StatusCode::OK, body).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("image/svg+xml; charset=utf-8"),
                );
                apply_obs_cors(resp.headers_mut());
                resp
            }
            "folded" | "collapsed" => {
                let mut resp = (StatusCode::OK, report.folded_stacks).into_response();
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                apply_obs_cors(resp.headers_mut());
                resp
            }
            "firefox" | "fxprof" => match report.firefox_profile {
                Some(fx_json) => json_with_cors(StatusCode::OK, fx_json),
                None => json_with_cors(
                    StatusCode::OK,
                    serde_json::json!({ "idle": true, "total_samples": 0 }),
                ),
            },
            _ => json_with_cors(StatusCode::OK, report),
        },
        Err(ObservabilityError::ProfilingDisabled) => json_with_cors(
            StatusCode::NOT_IMPLEMENTED,
            serde_json::json!({
                "enabled": false,
                "error": "cpu-profiling feature is not enabled in this build",
                "hint": "RUSTFLAGS=\"-C force-frame-pointers=yes\" cargo run --bin yam_server --features cpu-profiling -- --config config/config.example.ini"
            }),
        ),
        Err(ObservabilityError::ProfilingBusy) => json_with_cors(
            StatusCode::CONFLICT,
            serde_json::json!({
                "busy": true,
                "error": "another CPU profile capture is currently running"
            }),
        ),
        Err(err) => json_with_cors(
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::json!({ "error": err.to_string() }),
        ),
    }
}

/// `GET /rest/v1/overview`
pub(crate) async fn serve_overview(State(ctx): State<HttpServerContext>) -> Response {
    json_with_cors(StatusCode::OK, ctx.observability.overview())
}
