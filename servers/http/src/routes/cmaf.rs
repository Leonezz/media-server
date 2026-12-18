use axum::{
    Extension,
    body::Body,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::{
    errors::HttpServerResult, server::HttpServerContext, sessions::cmaf::session::CmafIngestSession,
};

use super::media::CmafIngest;

pub(crate) async fn serve_ingest(
    State(ctx): State<HttpServerContext>,
    shutdown: Option<Extension<tokio_util::sync::CancellationToken>>,
    CmafIngest(request): CmafIngest,
    body: Body,
) -> HttpServerResult<Response> {
    let shutdown = shutdown.map(|Extension(stop)| stop);
    CmafIngestSession::new(ctx.stream_center, request)
        .with_observability(&ctx.observability, shutdown.as_ref())
        .run(body)
        .await?;
    Ok(StatusCode::OK.into_response())
}
