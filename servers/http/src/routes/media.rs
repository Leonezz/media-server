//! Shared HTTP media admission. Extract from request parts only so an
//! unauthorized request never needs to poll or buffer the signaling body.
use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{HeaderMap, HeaderName, Method, StatusCode, header, request::Parts},
};
use mp4_adapter::cmaf::CmafMediaTrack;

use server_utils::{
    auth::{
        AuthCredential, AuthProtocol, AuthorizedRequest, Intent, PlayIntent, PublishIntent,
        RequestMeta, ResourceAction, ResourceIntent, authorize,
    },
    params::{
        FlvMode, HlsQuery, ParamError, decode_segment, parse_dash, parse_flv, parse_hls,
        parse_playback,
    },
};
use stream_types::{LayerId, LayerSelection, PlaybackOptions, StreamIdentifier, TrackSelection};

use crate::{
    errors::{HttpServerError, HttpServerResult},
    server::HttpServerContext,
    sessions::cmaf_packager::SegmentFormat,
};

/// The response header identifies exactly the session the browser opened.
/// It never carries a playback credential or a stream authorization token.
pub(super) fn live_response<S, E>(
    content_type: &'static str,
    session_id: String,
    lifetime: crate::sessions::PlaybackLifetime,
    stream: S,
) -> axum::response::Response
where
    S: futures::Stream<Item = Result<axum::body::Bytes, E>> + Send + 'static,
    E: Into<HttpServerError> + 'static,
{
    use axum::response::IntoResponse;
    use futures::TryStreamExt;

    // After headers are committed the status can no longer change. Both live
    // streams terminate on their first error and tear down before yielding it.
    let header_id = session_id.clone();
    let stream = stream.map_err(move |source| {
        let error: HttpServerError = source.into();
        yams_diagnostics::log_failure!(
            ERROR,
            "http.live_body",
            &error,
            error.reason(),
            "Live response body terminated",
            session_id = session_id.as_str(),
            content_type = content_type
        );
        error
    });
    (
        axum::Extension(lifetime),
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
            (HeaderName::from_static("x-yams-session-id"), header_id),
        ],
        axum::body::Body::from_stream(stream),
    )
        .into_response()
}

pub(crate) struct Flv(pub AuthorizedRequest<PlayIntent>, pub FlvMode);
pub(crate) struct Fmp4(pub AuthorizedRequest<PlayIntent>);
pub(crate) struct CmafIngest(pub AuthorizedRequest<PublishIntent>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HlsAsset {
    MasterPlaylist,
    MediaPlaylist,
    TsPlaylist,
    TsSegment(u64),
    SubtitlePlaylist,
    InitSegment,
    MediaSegment(u64),
    PartialSegment(u64, u32),
    SubtitleSegment(u64),
    SubtitleInitSegment,
    SubtitleCmafSegment(u64),
}

pub(crate) struct Hls {
    pub request: AuthorizedRequest<PlayIntent>,
    pub query: HlsQuery,
    pub asset: HlsAsset,
    pub instance_id: Option<String>,
    pub has_path_layer: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DashAsset {
    Manifest,
    InitSegment(Option<CmafMediaTrack>),
    MediaSegment(u64, Option<CmafMediaTrack>),
    SubtitleInitSegment,
    SubtitleMediaSegment(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DashProfile {
    Cmaf,
    IsoffLive,
}

impl DashProfile {
    pub(super) fn format(self) -> SegmentFormat {
        match self {
            Self::Cmaf => SegmentFormat::Cmaf,
            Self::IsoffLive => SegmentFormat::DashIsoff,
        }
    }

    pub(super) fn asset_prefix(self) -> &'static str {
        match self {
            Self::Cmaf => "",
            Self::IsoffLive => "isoff_",
        }
    }
}

pub(crate) struct Dash {
    pub request: AuthorizedRequest<PlayIntent>,
    pub(super) profile: DashProfile,
    pub asset: DashAsset,
    pub instance_id: Option<String>,
}

pub(crate) fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub(crate) fn format_playback_query_suffix(
    tracks: TrackSelection,
    query_layer: Option<&str>,
) -> String {
    let mut params = Vec::with_capacity(2);
    match tracks {
        TrackSelection::Auto => {}
        TrackSelection::AudioOnly => params.push("tracks=audio".to_owned()),
        TrackSelection::VideoOnly => params.push("tracks=video".to_owned()),
    }
    if let Some(layer) = query_layer {
        params.push(format!("layer={}", encode_path_segment(layer)));
    }
    if params.is_empty() {
        String::new()
    } else {
        format!("?{}", params.join("&"))
    }
}

pub(crate) struct Whip(pub AuthorizedRequest<PublishIntent>);
pub(crate) struct Whep(pub AuthorizedRequest<PlayIntent>);
pub(crate) struct Resource(
    pub AuthorizedRequest<ResourceIntent>,
    pub webrtc_signaling::MutationDecision,
);

pub(super) fn single_header(
    headers: &HeaderMap,
    name: HeaderName,
) -> HttpServerResult<Option<&str>> {
    let mut values = headers.get_all(name).iter();
    let value = values.next();
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    value
        .map(|v| v.to_str().map_err(|_| StatusCode::BAD_REQUEST.into()))
        .transpose()
}

#[tracing::instrument(target = "yams.span", name = "http.admit", skip_all)]
pub(crate) async fn admit<T: Intent + Send>(
    parts: &Parts,
    ctx: &HttpServerContext,
    protocol: AuthProtocol,
    intent: T,
) -> HttpServerResult<AuthorizedRequest<T>> {
    let credential = single_header(&parts.headers, header::AUTHORIZATION)?
        .map(AuthCredential::from_authorization_header)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .unwrap_or_default();
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|addr| addr.0);
    let meta = RequestMeta::new(protocol, peer, None);
    Ok(authorize(&ctx.auth, meta, intent, &credential).await?)
}

// The router has matched exactly two trailing segments. Read those raw
// segments to detect malformed escapes and decode each exactly once.
pub(super) fn stream_target(parts: &Parts, suffix: &str) -> Result<StreamIdentifier, ParamError> {
    let mut segments = parts.uri.path().rsplit('/');
    let name = decode_segment(segments.next().ok_or(ParamError::Target)?)?;
    let app = decode_segment(segments.next().ok_or(ParamError::Target)?)?;
    let stream_name = name.strip_suffix(suffix).ok_or(ParamError::Target)?;
    StreamIdentifier::new(app, stream_name.to_owned()).map_err(|_| ParamError::Target)
}

impl FromRequestParts<HttpServerContext> for Flv {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let stream = stream_target(parts, ".flv")?;
        let (options, mode) = parse_flv(parts.uri.query())?;
        let request = admit(
            parts,
            ctx,
            AuthProtocol::HttpFlv,
            PlayIntent { stream, options },
        )
        .await?;
        Ok(Self(request, mode))
    }
}

impl FromRequestParts<HttpServerContext> for Fmp4 {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let stream = stream_target(parts, ".mp4")?;
        let options = parse_playback(parts.uri.query())?;
        let request = admit(
            parts,
            ctx,
            AuthProtocol::HttpFmp4,
            PlayIntent { stream, options },
        )
        .await?;
        Ok(Self(request))
    }
}

impl FromRequestParts<HttpServerContext> for CmafIngest {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        if parts.uri.query().is_some() {
            return Err(ParamError::Unexpected.into());
        }
        let stream = stream_target(parts, "")?;
        Ok(Self(
            admit(
                parts,
                ctx,
                AuthProtocol::CmafIngest,
                PublishIntent { stream },
            )
            .await?,
        ))
    }
}

type LayeredAssetPath = (StreamIdentifier, Option<LayerId>, Option<String>, String);

fn parse_layered_asset_path(path: &str, prefix: &str) -> Result<LayeredAssetPath, ParamError> {
    let tail = path.strip_prefix(prefix).ok_or(ParamError::Target)?;
    let segs: Vec<&str> = tail.split('/').collect();
    let (raw_app, raw_stream, path_layer, raw_instance, raw_file) = match segs.as_slice() {
        [app, stream, file] => (*app, *stream, None, None, *file),
        [app, stream, "layers", layer, file] => (
            *app,
            *stream,
            Some(LayerId::new(decode_segment(layer)?).map_err(|_| ParamError::Invalid("layer"))?),
            None,
            *file,
        ),
        [app, stream, "instances", instance, file] => (*app, *stream, None, Some(*instance), *file),
        [app, stream, "layers", layer, "instances", instance, file] => (
            *app,
            *stream,
            Some(LayerId::new(decode_segment(layer)?).map_err(|_| ParamError::Invalid("layer"))?),
            Some(*instance),
            *file,
        ),
        _ => return Err(ParamError::Target),
    };

    let instance_id = match raw_instance {
        Some(raw) => {
            let decoded = decode_segment(raw)?;
            if decoded.is_empty()
                || decoded.len() > 64
                || !decoded
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(ParamError::Target);
            }
            Some(decoded)
        }
        None => None,
    };

    let app = decode_segment(raw_app)?;
    let stream_name = decode_segment(raw_stream)?;
    let file = decode_segment(raw_file)?;
    let stream = StreamIdentifier::new(app, stream_name).map_err(|_| ParamError::Target)?;
    Ok((stream, path_layer, instance_id, file))
}

fn apply_path_layer(
    options: PlaybackOptions,
    path_layer: Option<LayerId>,
) -> Result<PlaybackOptions, ParamError> {
    let Some(layer_id) = path_layer else {
        return Ok(options);
    };
    if options.preferred_layer().is_some() {
        return Err(ParamError::Duplicate("layer"));
    }
    PlaybackOptions::new(
        options.tracks(),
        options.replay(),
        LayerSelection::Fixed(layer_id),
    )
    .map_err(|_| ParamError::Invalid("layer"))
}

fn parse_segment(other: &str, suffix: &str) -> Option<u64> {
    let num = other.strip_prefix("seg_")?.strip_suffix(suffix)?;
    if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        num.parse::<u64>().ok()
    } else {
        None
    }
}

fn parse_hls_asset(
    file: &str,
    has_layer_prefix: bool,
    has_instance: bool,
) -> Result<HlsAsset, ParamError> {
    match file {
        "master.m3u8" if !has_layer_prefix && !has_instance => Ok(HlsAsset::MasterPlaylist),
        "index.m3u8" => Ok(HlsAsset::MediaPlaylist),
        "index-ts.m3u8" => Ok(HlsAsset::TsPlaylist),
        "subs.m3u8" => Ok(HlsAsset::SubtitlePlaylist),
        "init.mp4" => Ok(HlsAsset::InitSegment),
        "sub_init.mp4" => Ok(HlsAsset::SubtitleInitSegment),
        other => {
            if let Some(msn) = parse_segment(other, ".m4s") {
                return Ok(HlsAsset::MediaSegment(msn));
            }
            if let Some(msn) = parse_segment(other, ".ts") {
                return Ok(HlsAsset::TsSegment(msn));
            }
            if let Some(num) = other
                .strip_prefix("sub_seg_")
                .and_then(|s| s.strip_suffix(".m4s"))
                && !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit())
            {
                let msn = num.parse::<u64>().map_err(|_| ParamError::Target)?;
                return Ok(HlsAsset::SubtitleCmafSegment(msn));
            }
            if let Some(num) = other
                .strip_prefix("sub_")
                .and_then(|s| s.strip_suffix(".vtt"))
                && !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit())
            {
                let msn = num.parse::<u64>().map_err(|_| ParamError::Target)?;
                return Ok(HlsAsset::SubtitleSegment(msn));
            }
            if let Some(rest) = other
                .strip_prefix("part_")
                .and_then(|s| s.strip_suffix(".m4s"))
                && let Some((msn_s, part_s)) = rest.split_once('_')
                && !msn_s.is_empty()
                && !part_s.is_empty()
                && msn_s.bytes().all(|b| b.is_ascii_digit())
                && part_s.bytes().all(|b| b.is_ascii_digit())
            {
                let msn = msn_s.parse::<u64>().map_err(|_| ParamError::Target)?;
                let part = part_s.parse::<u32>().map_err(|_| ParamError::Target)?;
                return Ok(HlsAsset::PartialSegment(msn, part));
            }
            Err(ParamError::Target)
        }
    }
}

pub(super) fn dash_track_prefix(track: Option<CmafMediaTrack>) -> &'static str {
    match track {
        Some(CmafMediaTrack::Video) => "video_",
        Some(CmafMediaTrack::Audio) => "audio_",
        None => "",
    }
}

fn parse_dash_asset(
    file: &str,
    has_layer_prefix: bool,
    has_instance: bool,
) -> Result<(DashProfile, DashAsset), ParamError> {
    if !has_layer_prefix && !has_instance {
        match file {
            "manifest.mpd" => return Ok((DashProfile::Cmaf, DashAsset::Manifest)),
            "manifest-isoff.mpd" => return Ok((DashProfile::IsoffLive, DashAsset::Manifest)),
            _ => {}
        }
    }
    let (profile, name) = file
        .strip_prefix(DashProfile::IsoffLive.asset_prefix())
        .map_or((DashProfile::Cmaf, file), |name| {
            (DashProfile::IsoffLive, name)
        });
    parse_dash_media(name).map(|asset| (profile, asset))
}

fn parse_dash_media(file: &str) -> Result<DashAsset, ParamError> {
    match file {
        "sub_init.mp4" => Ok(DashAsset::SubtitleInitSegment),
        other => {
            if let Some(num) = other
                .strip_prefix("sub_seg_")
                .and_then(|s| s.strip_suffix(".m4s"))
                && !num.is_empty()
                && num.bytes().all(|b| b.is_ascii_digit())
            {
                let msn = num.parse::<u64>().map_err(|_| ParamError::Target)?;
                return Ok(DashAsset::SubtitleMediaSegment(msn));
            }
            let (track, name) = [CmafMediaTrack::Video, CmafMediaTrack::Audio]
                .into_iter()
                .find_map(|kind| {
                    other
                        .strip_prefix(dash_track_prefix(Some(kind)))
                        .map(|name| (Some(kind), name))
                })
                .unwrap_or((None, other));
            if name == "init.mp4" {
                return Ok(DashAsset::InitSegment(track));
            }
            parse_segment(name, ".m4s")
                .map(|msn| DashAsset::MediaSegment(msn, track))
                .ok_or(ParamError::Target)
        }
    }
}

pub(crate) fn classify_dash_asset(path: &str) -> &'static str {
    let path = path.split('?').next().unwrap_or(path);
    let Some(tail) = path.strip_prefix("/dash/v1/") else {
        return "other";
    };
    let mut it = tail.split('/');
    let (Some(_app), Some(_stream), Some(third)) = (it.next(), it.next(), it.next()) else {
        return "other";
    };
    let (has_layer, has_instance, raw_file) =
        match (third, it.next(), it.next(), it.next(), it.next()) {
            (file, None, None, None, None) => (false, false, file),
            ("layers", Some(_), Some(file), None, None) => (true, false, file),
            ("instances", Some(_), Some(file), None, None) => (false, true, file),
            ("layers", Some(_), Some("instances"), Some(_), Some(file)) if it.next().is_none() => {
                (true, true, file)
            }
            _ => return "other",
        };
    let Ok(file) = decode_segment(raw_file) else {
        return "other";
    };
    match parse_dash_asset(&file, has_layer, has_instance).map(|(_, asset)| asset) {
        Ok(DashAsset::Manifest) => "manifest",
        Ok(DashAsset::InitSegment(_) | DashAsset::SubtitleInitSegment) => "init",
        Ok(DashAsset::MediaSegment(..) | DashAsset::SubtitleMediaSegment(_)) => "segment",
        Err(_) => "other",
    }
}

impl FromRequestParts<HttpServerContext> for Hls {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let (stream, path_layer, instance_id, file) =
            parse_layered_asset_path(parts.uri.path(), "/hls/v1/")?;
        let has_path_layer = path_layer.is_some();
        let asset = parse_hls_asset(&file, has_path_layer, instance_id.is_some())?;

        let (options, query) = parse_hls(parts.uri.query())?;
        if asset != HlsAsset::MediaPlaylist && query.has_ll_params() {
            return Err(ParamError::Unexpected.into());
        }
        let options = apply_path_layer(options, path_layer)?;

        let request = admit(
            parts,
            ctx,
            AuthProtocol::Hls,
            PlayIntent { stream, options },
        )
        .await?;
        if instance_id.is_none()
            && matches!(
                asset,
                HlsAsset::InitSegment
                    | HlsAsset::MediaSegment(_)
                    | HlsAsset::TsSegment(_)
                    | HlsAsset::PartialSegment(_, _)
                    | HlsAsset::SubtitleSegment(_)
                    | HlsAsset::SubtitleInitSegment
                    | HlsAsset::SubtitleCmafSegment(_)
            )
        {
            return Err(StatusCode::NOT_FOUND.into());
        }
        Ok(Self {
            request,
            query,
            asset,
            instance_id,
            has_path_layer,
        })
    }
}

impl FromRequestParts<HttpServerContext> for Dash {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let (stream, path_layer, instance_id, file) =
            parse_layered_asset_path(parts.uri.path(), "/dash/v1/")?;
        let (profile, asset) =
            parse_dash_asset(&file, path_layer.is_some(), instance_id.is_some())?;
        let options = apply_path_layer(parse_dash(parts.uri.query())?, path_layer)?;

        let request = admit(
            parts,
            ctx,
            AuthProtocol::Dash,
            PlayIntent { stream, options },
        )
        .await?;
        if instance_id.is_none() && asset != DashAsset::Manifest {
            return Err(StatusCode::NOT_FOUND.into());
        }
        Ok(Self {
            request,
            profile,
            asset,
            instance_id,
        })
    }
}

impl FromRequestParts<HttpServerContext> for Whip {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        if parts.uri.query().is_some() {
            return Err(ParamError::Unexpected.into());
        }
        let stream = stream_target(parts, "")?;
        Ok(Self(
            admit(parts, ctx, AuthProtocol::Whip, PublishIntent { stream }).await?,
        ))
    }
}

impl FromRequestParts<HttpServerContext> for Whep {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        let stream = stream_target(parts, "")?;
        let options = parse_playback(parts.uri.query())?;
        Ok(Self(
            admit(
                parts,
                ctx,
                AuthProtocol::Whep,
                PlayIntent { stream, options },
            )
            .await?,
        ))
    }
}

impl FromRequestParts<HttpServerContext> for Resource {
    type Rejection = HttpServerError;
    async fn from_request_parts(
        parts: &mut Parts,
        ctx: &HttpServerContext,
    ) -> HttpServerResult<Self> {
        if parts.uri.query().is_some() {
            return Err(ParamError::Unexpected.into());
        }
        let path = parts
            .uri
            .path()
            .strip_prefix("/webrtc/v1/resource/")
            .ok_or(ParamError::Target)?;
        let layer = path.strip_suffix("/layer");
        let session_id = decode_segment(layer.unwrap_or(path))?;
        if session_id.is_empty()
            || !session_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        {
            return Err(ParamError::Target.into());
        }
        let action = match (&parts.method, layer.is_some()) {
            (&Method::PATCH, false) => ResourceAction::Patch,
            (&Method::DELETE, false) => ResourceAction::Delete,
            (&Method::PATCH, true) => ResourceAction::SelectLayer,
            (&Method::DELETE, true) => ResourceAction::ResetLayer,
            _ => return Err(StatusCode::METHOD_NOT_ALLOWED.into()),
        };
        Ok(Self(
            admit(
                parts,
                ctx,
                AuthProtocol::WebRtcResource,
                ResourceIntent { session_id, action },
            )
            .await?,
            parts
                .extensions
                .remove::<webrtc_signaling::MutationDecision>()
                .unwrap_or_default(),
        ))
    }
}

/// The layer is installed on management routes only. Unclassified routes fail closed.
pub(crate) async fn management(
    axum::extract::State(ctx): axum::extract::State<HttpServerContext>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> HttpServerResult<axum::response::Response> {
    use axum::{body::Body, extract::MatchedPath};
    use futures::StreamExt;
    use server_utils::auth::ManagementAction::*;
    if req.method() == Method::OPTIONS {
        return Ok(next.run(req).await);
    }
    let (mut parts, body) = req.into_parts();
    let route = parts
        .extensions
        .get::<MatchedPath>()
        .ok_or(StatusCode::FORBIDDEN)?
        .as_str();
    let action = match route {
        "/rest/v1/hello" | "/rest/v1/server-info" => ServerInfo,
        super::NODE_PATH => ReadNode,
        super::NODE_WATCH_PATH => WatchNode,
        "/rest/v1/moq-endpoint" => MoqEndpoint,
        "/rest/v1/overview" => Overview,
        "/rest/v1/system/cpu" => SystemCpu,
        "/debug/pprof/profile" => CpuProfile,
        "/metrics" => Metrics,
        "/rest/v1/relays"
        | "/rest/v1/relays/{id}"
        | "/rest/v1/relays/{id}/start"
        | "/rest/v1/relays/{id}/stop" => {
            super::relays::action(&parts.method, route, parts.uri.path())?
        }
        "/rest/v1/streams" => ListStreams,
        "/rest/v1/streams/{app}/{stream}" => ReadStream(stream_target(&parts, "")?),
        "/rest/v1/sessions" => ListSessions,
        "/rest/v1/sessions/{session_id}" => ReadSession(decode_segment(
            parts
                .uri
                .path()
                .rsplit('/')
                .next()
                .ok_or(ParamError::Target)?,
        )?),
        "/rest/v1/events" => EventHistory,
        "/rest/v1/events/stream" => LiveEvents,
        _ => return Err(StatusCode::FORBIDDEN.into()),
    };
    let live = matches!(action, LiveEvents | WatchNode);
    let node_watch = matches!(action, WatchNode);
    let authorized = admit(&parts, &ctx, AuthProtocol::Management, action).await?;
    let grant = authorized.grant();
    let relay_write = route.starts_with("/rest/v1/relays")
        && matches!(parts.method, Method::POST | Method::DELETE);
    if route.starts_with("/rest/v1/relays") {
        parts.extensions.insert(authorized.clone());
    }
    parts.extensions.insert(grant.access_scope());
    parts.headers.remove(header::AUTHORIZATION);
    let req = axum::extract::Request::from_parts(parts, body);
    // The write handler inherits the grant deadline and distinguishes
    // pre-dispatch expiry from a lost acknowledgement after submission.
    if relay_write {
        return Ok(next.run(req).await);
    }
    let mut response = tokio::select! {
        biased;
        _=grant.expired()=>return Err(StatusCode::FORBIDDEN.into()),
        r=next.run(req)=>r,
    };
    if node_watch && response.status().is_success() {
        response
            .extensions_mut()
            .insert(crate::server::watch_delivery::WatchGrant(grant.expires_at));
    }
    Ok(if let Some(at) = grant.expires_at.filter(|_| live) {
        response.map(|body| {
            Body::from_stream(
                body.into_data_stream()
                    .take_until(tokio::time::sleep_until(at)),
            )
        })
    } else {
        response
    })
}
