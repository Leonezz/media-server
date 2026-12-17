use axum::{
    body::Body,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::cmaf::{obs::CmafIngestSessionObs, session::CmafIngestSession},
};

use super::media::CmafIngest;

pub(crate) async fn serve_ingest(
    State(ctx): State<HttpServerContext>,
    CmafIngest(request): CmafIngest,
    body: Body,
) -> HttpServerResult<Response> {
    let obs =
        CmafIngestSessionObs::register(&ctx.observability, request.payload().stream.to_string());
    CmafIngestSession::new(ctx.stream_center, request)
        .with_observability(obs)
        .run(body)
        .await?;
    Ok(StatusCode::OK.into_response())
}
