use std::collections::HashMap;

use axum::http::{HeaderMap, header};
use server_utils::{
    auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest},
    stream_properities::StreamProperties,
};

use crate::{
    errors::HttpServerError,
    server::HttpServerContext,
    sessions::httpflv::{
        obs::HttpFlvSessionObs,
        session::{HttpFlvSession, HttpFlvSessionConfig},
    },
};

#[derive(Debug, Default, serde::Deserialize)]
pub struct HttpFlvPullRequest {
    #[serde(alias = "audioOnly", alias = "audio_only", alias = "audio-only")]
    audio_only: Option<bool>,
    #[serde(alias = "videoOnly", alias = "video_only", alias = "vudio-only")]
    video_only: Option<bool>,
    #[serde(
        alias = "backtrackGopCnt",
        alias = "backtrack-gop-cnt",
        alias = "backtrack_gop_cnt"
    )]
    backtrack_gop_cnt: Option<usize>,
    #[serde(alias = "modex", alias = "modEx", alias = "mod_ex")]
    mod_ex: Option<String>,
    legacy: Option<String>,
    #[serde(flatten)]
    extra_query: HashMap<String, String>,
}

pub(crate) async fn serve(
    axum::extract::State(ctx): axum::extract::State<HttpServerContext>,
    axum::extract::Path((app, stream)): axum::extract::Path<(String, String)>,
    axum::extract::Query(params): axum::extract::Query<HttpFlvPullRequest>,
    headers: HeaderMap,
) -> impl axum::response::IntoResponse {
    tracing::info!(
        "get http flv pull request, app: {}, stream: {}, params: {:?}",
        app,
        stream,
        params
    );
    let stream_name = stream.strip_suffix(".flv").unwrap_or(&stream);
    if app.is_empty() || stream_name.is_empty() {
        return Err(HttpServerError::BadRequest(format!(
            "bad app and stream, app: {}, stream: {}",
            app, stream
        )));
    }

    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let auth_req = AuthRequest::new(AuthProtocol::HttpFlv, AuthAction::Play)
        .with_stream(app.clone(), stream_name.to_owned())
        .with_credential(AuthCredential::from_header_or_query(
            auth_header,
            &params.extra_query,
        ))
        .with_query_params(params.extra_query.clone());
    match ctx.auth.authenticate(&auth_req).await {
        AuthDecision::Allow => {}
        AuthDecision::Unauthorized { reason, challenge } => {
            HttpFlvSessionObs::on_request_status("401");
            return Err(HttpServerError::Unauthorized { reason, challenge });
        }
        AuthDecision::Forbidden { reason } => {
            HttpFlvSessionObs::on_request_status("403");
            return Err(HttpServerError::Forbidden(reason));
        }
    }

    let stream_key = format!("{app}/{stream_name}");

    let mut ctx_params = params.extra_query;
    if params.audio_only.unwrap_or(false) {
        ctx_params.insert(super::params::AUDIO_ONLY_KEY.to_owned(), String::new());
    }
    if params.video_only.unwrap_or(false) {
        ctx_params.insert(super::params::VIDEO_ONLY_KEY.to_owned(), String::new());
    }
    if let Some(cnt) = params.backtrack_gop_cnt {
        ctx_params.insert(super::params::BACKTRACK_GOP_KEY.to_owned(), cnt.to_string());
    }
    if let Some(mod_ex) = params.mod_ex {
        ctx_params.insert(super::params::MOD_EX_KEY.to_owned(), mod_ex);
    }
    if let Some(legacy) = params.legacy {
        ctx_params.insert(super::params::LEGACY_KEY.to_owned(), legacy);
    }

    let chunk_size = 4_096;
    let session_obs = HttpFlvSessionObs::register(&ctx.observability, stream_key, chunk_size);

    let session = HttpFlvSession::new(
        HttpFlvSessionConfig {
            chunk_size,
            write_timeout_ms: 10_000,
            read_timeout_ms: 10_000,
        },
        ctx.stream_center_event_sender.clone(),
        StreamProperties {
            app,
            stream_name: stream_name.to_owned(),
            stream_context: ctx_params,
        },
    )
    .with_observability(session_obs);

    let subscribe_response = match session.subscribe_from_stream_center().await {
        Ok(resp) => resp,
        Err(err) => {
            HttpFlvSessionObs::on_request_status("404");
            return Err(err.into());
        }
    };
    let body_stream = session.into_body_stream(subscribe_response)?;
    HttpFlvSessionObs::on_request_status("200");

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "video/x-flv")
        .header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(axum::body::Body::from_stream(body_stream).into_data_stream())
        .unwrap())
}
