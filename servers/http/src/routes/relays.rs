//! Management receives an authorized action, never an outbound URL.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Extension, Json,
    body::{HttpBody, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use iana_formats::media_types::mime_matches;
use serde::Deserialize;
use server_utils::{
    auth::{AuthorizedRequest, ManagementAction},
    params::decode_segment,
};
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;
use yams_diagnostics::{ResultExt, frame, reason};

use super::media::single_header;
use crate::{
    config::{RelayCommand, RelayJobInfo, RelayRejection, RelayRejectionKind},
    errors::{HttpServerError, HttpServerResult},
    server::HttpServerContext,
};

const NO_STORE: [(header::HeaderName, &str); 1] = [(header::CACHE_CONTROL, "no-store")];
const MAX_CREATE: usize = 512;
type Authorized = AuthorizedRequest<ManagementAction>;

/// Only a dispatched mutation can have an unknown result during listener shutdown.
#[derive(Clone, Default)]
pub(crate) struct Dispatch(Arc<AtomicBool>);

impl Dispatch {
    pub(crate) fn submitted(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) fn unknown_response() -> Response {
    (
        StatusCode::GATEWAY_TIMEOUT,
        NO_STORE,
        Json(serde_json::json!({"code":"relay.outcome_unknown"})),
    )
        .into_response()
}

pub(super) fn action(
    method: &Method,
    route: &str,
    path: &str,
) -> HttpServerResult<ManagementAction> {
    use ManagementAction::*;
    // Extract exactly the path segment matched by Axum once. The handler
    // executes the authorized ID, without reinterpreting the request URI.
    let id = || -> HttpServerResult<String> {
        let raw = path
            .strip_prefix("/rest/v1/relays/")
            .and_then(|s| s.split('/').next())
            .ok_or(StatusCode::BAD_REQUEST)?;
        if raw.len() > 3 * 64 {
            return Err(StatusCode::BAD_REQUEST.into());
        }
        let id = decode_segment(raw)?;
        if id.len() > 64 {
            return Err(StatusCode::BAD_REQUEST.into());
        }
        Ok(id)
    };
    Ok(match (method, route) {
        (&Method::GET | &Method::HEAD, "/rest/v1/relays") => ListRelays,
        (&Method::POST, "/rest/v1/relays") => CreateRelay,
        (&Method::GET | &Method::HEAD, "/rest/v1/relays/{id}") => ReadRelay(id()?),
        (&Method::DELETE, "/rest/v1/relays/{id}") => DeleteRelay(id()?),
        (&Method::POST, "/rest/v1/relays/{id}/start") => StartRelay(id()?),
        (&Method::POST, "/rest/v1/relays/{id}/stop") => StopRelay(id()?),
        _ => return Err(StatusCode::METHOD_NOT_ALLOWED.into()),
    })
}

fn job_response(job: RelayJobInfo) -> Response {
    (
        NO_STORE,
        [(header::ETAG, format!("\"{}\"", job.revision))],
        Json(job),
    )
        .into_response()
}

pub(crate) async fn read(
    State(ctx): State<HttpServerContext>,
    Extension(auth): Extension<Authorized>,
    uri: Uri,
) -> HttpServerResult<Response> {
    if uri.query().is_some_and(|q| !q.is_empty()) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let jobs = ctx.relays.map_or_else(Vec::new, |owner| owner.jobs());
    match auth.payload() {
        ManagementAction::ListRelays => Ok((NO_STORE, Json(jobs)).into_response()),
        ManagementAction::ReadRelay(id) => jobs
            .into_iter()
            .find(|j| j.id == *id)
            .map(job_response)
            .ok_or(StatusCode::NOT_FOUND.into()),
        _ => Err(StatusCode::FORBIDDEN.into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    id: String,
    template: String,
}

/// Require a single strong, explicit revision. A wildcard could delete a
/// same-name job placed by a later controller.
fn revision(headers: &HeaderMap) -> HttpServerResult<Uuid> {
    let tag = single_header(headers, header::IF_MATCH)?.ok_or(StatusCode::PRECONDITION_REQUIRED)?;
    let raw = tag
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let parsed = Uuid::try_parse(raw).ctx(HttpServerError::RelayBody, |_| {
        frame!("relay.if_match").with_reason(reason!("relay.invalid_revision"))
    })?;
    if parsed.to_string() != raw {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    Ok(parsed)
}

fn deadline(auth: &Authorized) -> Instant {
    let end = auth.meta().received_at + Duration::from_secs(10);
    auth.grant().expires_at.map_or(end, |until| until.min(end))
}

async fn create(auth: Authorized, req: Request) -> HttpServerResult<Authorized> {
    if req.headers().contains_key(header::IF_MATCH) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    if !single_header(req.headers(), header::CONTENT_TYPE)?
        .is_some_and(|ct| mime_matches(ct, "application/json"))
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE.into());
    }
    let body = timeout_at(deadline(&auth), to_bytes(req.into_body(), MAX_CREATE))
        .await
        .ctx(HttpServerError::RelayBody, |_| {
            frame!("relay.read_body", limit = MAX_CREATE)
        })?
        .ctx(HttpServerError::RelayBody, |_| {
            frame!("relay.read_body", limit = MAX_CREATE)
        })?;
    let input: Create = serde_json::from_slice(&body).ctx(HttpServerError::RelayBody, |error| {
        frame!("relay.create", line = error.line(), column = error.column())
            .with_reason(reason!("relay.invalid_json"))
    })?;
    Ok(auth.authorize_relay_creation(input.id, input.template)?)
}

pub(crate) async fn write(
    State(ctx): State<HttpServerContext>,
    Extension(auth): Extension<Authorized>,
    req: Request,
) -> HttpServerResult<Response> {
    use ManagementAction::*;
    if req.uri().query().is_some() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let request_id = auth.meta().request_id;
    let dispatch = req.extensions().get::<Dispatch>().cloned();
    let (cmd, until) = if matches!(auth.payload(), CreateRelay) {
        let authorized = create(auth, req).await?;
        let until = deadline(&authorized);
        let (_, InstantiateRelay { id, template }, _) = authorized.into_parts() else {
            return Err(StatusCode::FORBIDDEN.into());
        };
        (RelayCommand::Create { id, template }, until)
    } else {
        if req.body().size_hint().exact() != Some(0) {
            return Err(StatusCode::BAD_REQUEST.into());
        }
        let revision = revision(req.headers())?;
        let until = deadline(&auth);
        let cmd = match auth.into_parts().1 {
            StartRelay(id) => RelayCommand::Start { id, revision },
            StopRelay(id) => RelayCommand::Stop { id, revision },
            DeleteRelay(id) => RelayCommand::Delete { id, revision },
            _ => return Err(StatusCode::FORBIDDEN.into()),
        };
        (cmd, until)
    };
    let owner = ctx.relays.ok_or(StatusCode::NOT_FOUND)?;
    if Instant::now() >= until {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let delete = matches!(cmd, RelayCommand::Delete { .. });
    if let Some(dispatch) = dispatch {
        dispatch.0.store(true, Ordering::Release);
    }
    let result = timeout_at(until, owner.execute(cmd, until))
        .await
        .unwrap_or_else(|error| {
            Err(RelayRejection {
                kind: RelayRejectionKind::Unknown,
                code: "relay.outcome_unknown",
                source: Box::new(error),
            })
        });
    Ok(match result {
        Ok(_) if delete => (StatusCode::NO_CONTENT, NO_STORE).into_response(),
        Ok(job) => job_response(job),
        Err(rejection) => {
            // A lost command reply is a management failure. Worker cleanup
            // failures are already reported by their session owner.
            if matches!(rejection.kind, RelayRejectionKind::Unknown) {
                yams_diagnostics::log_failure!(
                    WARN,
                    "relay.control",
                    &rejection,
                    reason!("relay.outcome_unknown"),
                    "relay command reply was not confirmed",
                    request_id = tracing::field::display(request_id)
                );
            }
            use RelayRejectionKind::*;
            let status = match rejection.kind {
                Invalid => StatusCode::BAD_REQUEST,
                Missing => StatusCode::NOT_FOUND,
                Stale => StatusCode::PRECONDITION_FAILED,
                Conflict => StatusCode::CONFLICT,
                Busy => StatusCode::SERVICE_UNAVAILABLE,
                Expired => StatusCode::REQUEST_TIMEOUT,
                Unknown | Unconfirmed => StatusCode::GATEWAY_TIMEOUT,
            };
            (
                status,
                NO_STORE,
                Json(serde_json::json!({"code":rejection.code})),
            )
                .into_response()
        }
    })
}
