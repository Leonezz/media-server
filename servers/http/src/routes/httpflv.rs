use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
};

use futures::StreamExt;
use server_utils::stream_properities::StreamProperties;
use tokio::sync::mpsc::{self};
use uuid::Uuid;

use crate::{
    errors::HttpServerError,
    server::HttpServerContext,
    sessions::httpflv::{
        obs::HttpFlvSessionNode,
        session::{HttpFlvSession, HttpFlvSessionConfig},
    },
};

#[derive(Debug, serde::Deserialize)]
pub struct HttpFlvPullRequest {
    #[serde(alias = "audioOnly")]
    #[serde(alias = "audio_only")]
    #[serde(alias = "audio-only")]
    audio_only: Option<bool>,
    #[serde(alias = "videoOnly")]
    #[serde(alias = "video_only")]
    #[serde(alias = "vudio-only")]
    video_only: Option<bool>,
    #[serde(alias = "backtrackGopCnt")]
    #[serde(alias = "backtrack-gop-cnt")]
    #[serde(alias = "backtrack_gop_cnt")]
    backtrack_gop_cnt: Option<usize>,
    #[serde(alias = "ctx")]
    _ctx: Option<String>,
}

pub(crate) async fn serve(
    axum::extract::State(ctx): axum::extract::State<HttpServerContext>,
    axum::extract::Path((app, stream)): axum::extract::Path<(String, String)>,
    axum::extract::Query(params): axum::extract::Query<HttpFlvPullRequest>,
) -> impl axum::response::IntoResponse {
    tracing::info!(
        "get http flv pull request, app: {}, stream: {}, params: {:?}",
        app,
        stream,
        params
    );
    if app.is_empty() || stream.is_empty() || !stream.ends_with(".flv") {
        return Err(HttpServerError::BadRequest(format!(
            "bad app and stream, app: {}, stream: {}",
            app, stream
        )));
    }
    let stream = stream.strip_suffix(".flv").unwrap();
    let stream_key = format!("{app}/{stream}");

    let mut ctx_params: HashMap<String, String> = HashMap::new();

    if params.audio_only.unwrap_or(false) {
        ctx_params.insert(super::params::AUDIO_ONLY_KEY.to_string(), "".to_string());
    }
    if params.video_only.unwrap_or(false) {
        ctx_params.insert(super::params::VIDEO_ONLY_KEY.to_string(), "".to_string());
    }
    if let Some(cnt) = params.backtrack_gop_cnt {
        ctx_params.insert(
            super::params::BACKTRACK_GOP_KEY.to_string(),
            cnt.to_string(),
        );
    }

    let (response_sender, response_receiver) = mpsc::unbounded_channel();
    let session_id = Uuid::now_v7().to_string();
    let chunk_size = 10_000;
    let mut labels = BTreeMap::new();
    labels.insert("stream".to_owned(), stream_key.clone());
    labels.insert("role".to_owned(), "play".to_owned());
    let obs_guard = ctx.observability.register(
        &session_id,
        labels,
        HttpFlvSessionNode::new(stream_key, chunk_size),
    );

    let mut session = HttpFlvSession::new(
        HttpFlvSessionConfig {
            chunk_size,
            write_timeout_ms: 10000,
            read_timeout_ms: 10000,
        },
        ctx.stream_center_event_sender.clone(),
        StreamProperties {
            app: app.to_string(),
            stream_name: stream.to_string(),
            stream_context: ctx_params,
        },
        response_sender,
    )
    .with_observability(session_id, obs_guard);

    let subscribe_response = match session.subscribe_from_stream_center().await {
        Ok(resp) => resp,
        Err(err) => {
            observability::counter!(
                "yams.httpflv.requests_total",
                "status" => "404"
            )
            .increment(1);
            return Err(err.into());
        }
    };
    observability::counter!(
        "yams.httpflv.requests_total",
        "status" => "200"
    )
    .increment(1);

    tokio::spawn(async move {
        let _ = session.serve_pull_request(subscribe_response).await;
        let _ = session.unsubscribe_from_stream_center().await;
    });

    Ok(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "video/x-flv")
        .header(axum::http::header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(
            axum::body::Body::from_stream(
                tokio_stream::wrappers::UnboundedReceiverStream::new(response_receiver)
                    .map(|chunk| Ok::<axum::body::Bytes, Infallible>(chunk.freeze())),
            )
            .into_data_stream(),
        )
        .unwrap())
}
