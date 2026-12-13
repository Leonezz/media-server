use axum::{
    body::Body,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{
    errors::HttpServerResult,
    server::HttpServerContext,
    sessions::httpfmp4::{
        ingest::CmafIngestSession,
        obs::{CmafIngestSessionObs, HttpFmp4SessionObs},
        session::{HttpFmp4Session, HttpFmp4SessionConfig},
    },
};

use super::media::{CmafIngest, Fmp4};

pub(crate) async fn serve_pull(
    State(ctx): State<HttpServerContext>,
    Fmp4(request): Fmp4,
) -> HttpServerResult<Response> {
    use futures::StreamExt;
    let grant = request.grant().clone();
    let obs =
        HttpFmp4SessionObs::register(&ctx.observability, request.payload().stream.to_string());
    let body = HttpFmp4Session::new(HttpFmp4SessionConfig::default(), ctx.stream_center, request)
        .with_observability(obs)
        .into_body_stream()
        .await?;
    Ok((
        [(header::CONTENT_TYPE, "video/mp4")],
        Body::from_stream(body.take_until(async move { grant.expired().await })),
    )
        .into_response())
}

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
