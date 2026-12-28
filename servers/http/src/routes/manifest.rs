//! Resolve one authorized publication across all HLS variants or DASH representations.

use std::sync::Arc;

use axum::{
    Extension,
    http::{StatusCode, header},
};

use server_utils::auth::{AuthError, AuthorizedRequest, PlayIntent};
use stream_center::errors::StreamCenterError;
use stream_types::{LayerId, LayerSelection};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::{HttpServerContext, delivery::WindowRequest},
    sessions::cmaf_packager::{
        CmafPackagerError, CmafPackagerHandle, CmafPackagerResult, ResolvedWindow, SegmentFormat,
        manager::SelectedPublication,
    },
};

use super::media::encode_path_segment;

#[derive(Clone, Copy)]
pub(super) enum ManifestScope {
    SingleWindow(SegmentFormat),
    AllLayers(SegmentFormat),
}

pub(super) async fn select_publication(
    ctx: &HttpServerContext,
    request: &AuthorizedRequest<PlayIntent>,
    scope: ManifestScope,
) -> CmafPackagerResult<(SelectedPublication, Vec<String>)> {
    use crate::sessions::{BoundedControl, GrantDeadline};

    let format = match scope {
        ManifestScope::SingleWindow(format) | ManifestScope::AllLayers(format) => format,
    };
    ctx.cmaf_packager.check_access(request, format)?;
    let mut expiry = GrantDeadline::new(request.grant().expires_at);
    let intent = request.payload();
    let layer = intent.options.preferred_layer();
    let tracks = intent.options.tracks();
    let expand = matches!(scope, ManifestScope::AllLayers(_)) && layer.is_none() && tracks.video();
    let layers_for = |desc: stream_center::events::StreamDescription| {
        if expand {
            desc.track_ids.simulcast_rids
        } else {
            Vec::new()
        }
    };
    let select = async {
        let (miss, observed) = match ctx
            .playback
            .inspect(&ctx.stream_center, &intent.stream, layer)
            .await
        {
            Ok(desc) => {
                let key = desc.key();
                let layers = layers_for(desc);
                match ctx
                    .cmaf_packager
                    .select_live(intent, format, &key, &layers, &ctx.playback)
                {
                    Ok(selection) => return Ok((selection, layers)),
                    Err(error @ StreamCenterError::PublicationChanged) => (error, Some(key)),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error @ StreamCenterError::StreamNotFound(_)) => (error, None),
            Err(error) => return Err(error.into()),
        };

        // Once a live generation was observed, an older EOS window cannot
        // stand in for it, even if the observed generation is now retiring.
        if let Some((key, layers)) = ctx.cmaf_packager.resolve_retained_manifest_layers(
            intent,
            format,
            observed.as_ref(),
            expand,
        ) {
            return Ok((SelectedPublication::Retained(key), layers));
        }
        if !ctx.playback.is_mapped(&intent.stream) {
            return Err(miss.into());
        }
        ctx.cmaf_packager
            .check_start_capacity(&intent.stream, None)?;
        let source = ctx
            .playback
            .acquire(&intent.stream, tracks)
            .await?
            .ok_or(miss)?;
        let desc = ctx
            .playback
            .inspect(&ctx.stream_center, &intent.stream, layer)
            .await?;
        if desc.snapshot.publication_id != source.key().id {
            return Err(StreamCenterError::PublicationChanged.into());
        }
        Ok((
            SelectedPublication::Leased(Arc::new(source)),
            layers_for(desc),
        ))
    };
    match expiry.run_control(select).await {
        BoundedControl::GrantExpired => Err(CmafPackagerError::Forbidden),
        BoundedControl::Timeout(elapsed) => Err(CmafPackagerError::describe_timeout(elapsed)),
        BoundedControl::Ready(result) => result,
    }
}

/// Keep protocol-specific readiness and snapshot decisions with the caller.
/// A successful subset wins, then an authorized failure, then a denial
/// if no layer could be authorized.
pub(super) async fn collect_layers<T, F>(
    ctx: &HttpServerContext,
    request: AuthorizedRequest<PlayIntent>,
    format: SegmentFormat,
    prepare: impl Fn(Arc<CmafPackagerHandle>, AuthorizedRequest<PlayIntent>) -> F,
) -> HttpServerResult<Vec<T>>
where
    F: Future<Output = CmafPackagerResult<T>> + Send,
{
    let (publication, layers) =
        select_publication(ctx, &request, ManifestScope::AllLayers(format)).await?;
    let load = |authorized: AuthorizedRequest<PlayIntent>| {
        let publication = &publication;
        let prepare = &prepare;
        async move {
            let handle = ctx
                .cmaf_packager
                .get_or_start_for_publication(
                    &authorized,
                    format,
                    Some(publication),
                    &ctx.stream_center,
                    &ctx.playback,
                    &ctx.observability,
                )
                .await?
                .handle;
            Ok::<_, HttpServerError>(prepare(handle, authorized).await?)
        }
    };

    if layers.is_empty() {
        return Ok(vec![load(request).await?]);
    }

    let mut prepared = Vec::new();
    let mut denied = false;
    let mut failure = None;
    for rid in layers {
        let Ok(layer) = LayerId::new(rid) else {
            continue;
        };
        let authorized = match request.authorize_sub_play(LayerSelection::Fixed(layer)) {
            Ok(sub) => sub,
            Err(AuthError::Forbidden { .. }) => {
                denied = true;
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        match load(authorized).await {
            Ok(item) => prepared.push(item),
            // A missing layer must not hide a more specific failure from another layer.
            Err(error) if error.status() == StatusCode::NOT_FOUND && failure.is_some() => {}
            Err(err) => failure = Some(err),
        }
    }
    if !prepared.is_empty() {
        Ok(prepared)
    } else if let Some(err) = failure {
        Err(err)
    } else if denied {
        Err(StatusCode::FORBIDDEN.into())
    } else {
        Err(StatusCode::NOT_FOUND.into())
    }
}

pub(super) fn instance_base(layer: Option<&str>, instance: &str) -> String {
    match layer {
        Some(rid) => format!("layers/{}/instances/{instance}/", encode_path_segment(rid)),
        None => format!("instances/{instance}/"),
    }
}

pub(super) fn segment_headers(mime: &'static str) -> [(axum::http::HeaderName, &'static str); 2] {
    [
        (header::CONTENT_TYPE, mime),
        (header::CACHE_CONTROL, "private, no-store"),
    ]
}

/// Only exact assets own a single window, including any wait before headers.
pub(super) fn bind_window(
    window: ResolvedWindow,
    request: Option<Extension<WindowRequest>>,
) -> Arc<CmafPackagerHandle> {
    if let Some(Extension(request)) = request {
        request.bind(
            &window.handle.delivery,
            window.handle.instance_id(),
            window.archive,
        );
    }
    window.handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use observability::ObservabilityHub;
    use server_utils::auth::{
        AdmissionService, AuthCredential, AuthProtocol, RequestMeta, authorize,
    };
    use std::time::Duration;
    use stream_center::stream_center::StreamCenter;
    use stream_types::StreamIdentifier;
    use tokio::sync::watch;
    use yams_diagnostics::find_source;

    use crate::{
        config::ServerProtocolsInfo,
        sessions::cmaf_packager::{CmafPackagerError, CmafPackagerManager},
    };

    #[derive(Debug)]
    struct ExpiringGrant(Duration);
    impl server_utils::auth::Authenticator for ExpiringGrant {
        fn authenticate<'a>(
            &'a self,
            _: &'a server_utils::auth::AuthRequest<'_>,
        ) -> server_utils::auth::AuthFuture<'a> {
            let ttl = self.0;
            Box::pin(async move {
                Ok(server_utils::auth::Identity {
                    subject: server_utils::auth::Subject::Authenticated {
                        issuer: "test".into(),
                        id: "u".into(),
                    },
                    expires_at: Some(tokio::time::Instant::now() + ttl),
                })
            })
        }
    }
    impl server_utils::auth::AccessPolicy for ExpiringGrant {
        fn evaluate(
            &self,
            _: server_utils::auth::PolicyInput<'_>,
        ) -> Result<server_utils::auth::Decision, AuthError> {
            Ok(server_utils::auth::Decision::Allow(Default::default()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn select_publication_times_out_with_503_and_respects_shorter_grant() {
        let _center = StreamCenter::new();
        let ctx = HttpServerContext {
            protocols_info: watch::channel(ServerProtocolsInfo::from_http_port(0)).1,
            moq_cert_hashes_getter: None,
            relays: None,
            node: None,
            playback: Default::default(),
            stream_center: _center.handle(),
            signaling: None,
            observability: ObservabilityHub::noop(),
            auth: AdmissionService::local_development(),
            client_ice_servers: Vec::new(),
            cmaf_packager: CmafPackagerManager::default(),
            vod_archive: None,
            httpfmp4_config: Default::default(),
            httpflv_chunk_size: crate::sessions::httpflv::session::DEFAULT_HTTPFLV_CHUNK_SIZE,
        };
        let id = StreamIdentifier::new("live".into(), "stalled_manifest".into()).unwrap();
        let auth = authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(
                AuthProtocol::Hls,
                Some("127.0.0.1:1234".parse().unwrap()),
                None,
            ),
            PlayIntent {
                stream: id.clone(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();

        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);

        let err = select_publication(&ctx, &auth, ManifestScope::AllLayers(SegmentFormat::Cmaf))
            .await
            .unwrap_err();
        assert!(matches!(err, CmafPackagerError::ControlTimeout(_)));
        assert!(find_source::<tokio::time::error::Elapsed>(&err).is_some());
        let http = HttpServerError::from(err);
        assert_eq!(http.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(http.reason().code(), "cmaf.describe_timeout");
        assert_eq!(
            http.into_response().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let output = logs.contents();
        assert_eq!(output.lines().count(), 1, "{output}");
        assert!(
            output.contains("WARN") && output.contains("cmaf.describe_timeout"),
            "{output}"
        );

        let short_auth = AdmissionService::new(
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
            Arc::new(ExpiringGrant(Duration::from_secs(1))),
        );
        let auth = authorize(
            &short_auth,
            RequestMeta::new(AuthProtocol::Hls, None, None),
            PlayIntent {
                stream: id,
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        let err = select_publication(&ctx, &auth, ManifestScope::AllLayers(SegmentFormat::Cmaf))
            .await
            .unwrap_err();
        assert!(matches!(err, CmafPackagerError::Forbidden));
    }
}
