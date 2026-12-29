//! HTTP signaling and ownership of the remote WHIP/WHEP resource.
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use client_utils::{
    auth::ClientAuth,
    http::{HttpClient, HttpClientBackend, HttpClientConnection, HttpMethod, HttpResponseHead},
    tap::{TapDir, TapEvent, TapRtpNegotiationId, TapSignalingEvent, WireTap},
};
use iana_formats::media_types::{MIME_APPLICATION_TRICKLE_ICE_SDPFRAG, mime_matches};
use serde_json::json;
use tokio::{runtime::Handle, task::JoinHandle, time};
use tokio_util::bytes::Bytes;
use url::Url;
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use webrtc_proto::{
    negotiate::SessionRole,
    types::{IceEntityTag, IceServerConfig, find_link_uri_by_rel},
};
use wire_codec::TextInspect;
use yams_diagnostics::{ContextError, ResultExt, frame, log_failure, log_task_exit, reason};

use super::{IceTransportPolicy, WebRtcClient, control::LayerCommand};
use crate::{
    engine::WebRtcClientEngine,
    errors::{WebRtcClientError, WebRtcClientResult},
};

const MIME_APPLICATION_SDP: &str = "application/sdp";
const MIME_APPLICATION_JSON: &str = "application/json";
const WHEP_EXT_LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";
pub(super) const MAX_SIGNALING_BODY_BYTES: usize = 256 * 1024;

/// A Trickle-only endpoint may omit the initial ETag. A supplied validator
/// must identify a single generation that can be used in a strong If-Match.
fn ice_etag(head: &HttpResponseHead) -> WebRtcClientResult<Option<String>> {
    let mut tags = head.header_values("ETag");
    let Some(value) = tags.next() else {
        return Ok(None);
    };
    if tags.next().is_none()
        && let Ok(tag) = IceEntityTag::parse_text(value)
        && let Some(strong) = tag.into_strong()
    {
        return Ok(Some(strong));
    }
    Err(WebRtcClientError::Protocol(
        "invalid ICE session ETag".into(),
    ))
}

/// Decoding a borrowed body keeps SDP bytes out of the error chain, including on restart.
#[track_caller]
pub(super) fn decode_sdp<'a>(
    body: &'a [u8],
    kind: &'static str,
    invalid: fn(ContextError) -> WebRtcClientError,
) -> WebRtcClientResult<&'a str> {
    std::str::from_utf8(body).ctx(invalid, |e| {
        frame!("webrtc.decode_sdp", kind, bytes = body.len()).with_reason(reason!(
            "webrtc.invalid_utf8",
            byte_offset = e.valid_up_to()
        ))
    })
}

/// A successful POST allocates a resource as soon as its Location is known,
/// even if reading the body or negotiating SDP subsequently fails.
#[must_use = "dropping the resource starts session cleanup"]
pub(super) struct Resource<B: HttpClientBackend, T: WireTap> {
    http: Arc<HttpClient<B>>,
    tap: Arc<Mutex<T>>,
    resource_url: Url,
    etag: Option<String>,
    layer_url: Option<Url>,
    cleanup: Option<Handle>,
}

impl<B: HttpClientBackend, T: WireTap> Resource<B, T> {
    /// Transfer ownership of cleanup before spawning. Cancelling close() cannot
    /// cancel this bounded task or start another DELETE through Drop.
    fn start_delete(&mut self) -> Option<JoinHandle<()>> {
        let runtime = self.cleanup.take()?;
        let http = self.http.clone();
        let tap = self.tap.clone();
        let url = self.resource_url.clone();
        Some(runtime.spawn(async move {
            let request =
                http.execute_with_tap(&url, HttpMethod::Delete, Vec::new(), Bytes::new(), tap);
            match time::timeout(http.config().connect_timeout, request).await {
                Ok(Ok((_, head, _))) if (200..300).contains(&head.status) => {}
                Ok(Ok((_, head, _))) => {
                    tracing::debug!(
                        operation = "webrtc.delete",
                        code = "http.status",
                        status = head.status,
                        "Session DELETE rejected"
                    )
                }
                Ok(Err(error)) => log_failure!(
                    DEBUG,
                    "webrtc.delete",
                    &error,
                    error.reason(),
                    "Session DELETE failed"
                ),
                Err(error) => log_failure!(
                    DEBUG,
                    "webrtc.delete",
                    &error,
                    reason!("client.timeout"),
                    "Session DELETE timed out"
                ),
            }
        }))
    }

    pub(super) async fn close(mut self) {
        if let Some(task) = self.start_delete()
            && let Err(error) = task.await
        {
            log_task_exit!("webrtc.delete", &error);
        }
    }
}

impl<B: HttpClientBackend, T: WireTap> Drop for Resource<B, T> {
    fn drop(&mut self) {
        drop(self.start_delete());
    }
}

pub(super) struct Created<B: HttpClientBackend, T: WireTap> {
    pub(super) resource: Resource<B, T>,
    pub(super) ice_servers: Vec<IceServerConfig>,
    pub(super) response: B::Connection<T>,
}

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    pub(super) fn emit_sdp_tap(
        &self,
        kind: &'static str,
        direction: TapDir,
        sdp_text: &str,
        negotiation: Option<TapRtpNegotiationId>,
    ) {
        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::Sdp {
                    kind,
                    direction,
                    negotiation,
                    sdp_text: Arc::from(sdp_text),
                }),
            );
        }
    }

    pub(super) async fn discover_ice_servers(
        &self,
        http: &HttpClient<B>,
        url: &Url,
    ) -> WebRtcClientResult<Vec<IceServerConfig>> {
        let need_preflight = self.config.preflight_options
            || (self.config.transport_policy == IceTransportPolicy::RelayOnly
                && self.config.ice_servers.is_empty());
        if !need_preflight {
            return Ok(Vec::new());
        }

        let (_, head, mut conn) = http
            .execute_with_tap(
                url,
                HttpMethod::Options,
                Vec::new(),
                Bytes::new(),
                self.tap.clone(),
            )
            .await?;
        // Only the Link headers are used for discovery. A failed drain cannot
        // invalidate a complete set of headers or prevent the subsequent POST.
        if let Err(error) = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await {
            log_failure!(
                DEBUG,
                "ice.options_body",
                &error,
                error.reason(),
                "ICE discovery response body was not drained",
                status = head.status
            );
        }
        if !(200..300).contains(&head.status) {
            tracing::debug!(
                operation = "ice.options",
                status = head.status,
                "ICE discovery unavailable, proceeding without OPTIONS links"
            );
            return Ok(Vec::new());
        }
        Ok(IceServerConfig::parse_from_link_headers(
            head.header_values("Link"),
        ))
    }

    pub(super) async fn post_sdp_offer(
        &self,
        http: Arc<HttpClient<B>>,
        url: &Url,
        offer: Option<(SessionRole, &str)>,
    ) -> WebRtcClientResult<Created<B, T>> {
        let mut headers = vec![("Accept".to_owned(), MIME_APPLICATION_SDP.to_owned())];
        if self.config.follow_whep_tracks
            && self.config.want_audio
            && self.config.want_video
            && !matches!(offer, Some((SessionRole::WhipPublish, _)))
        {
            headers.push(("Yams-Follow-Tracks".to_owned(), "1".to_owned()));
        }
        let body = match offer {
            Some((_, sdp)) => {
                headers.push(("Content-Type".to_owned(), MIME_APPLICATION_SDP.to_owned()));
                Bytes::copy_from_slice(sdp.as_bytes())
            }
            None => Bytes::new(),
        };

        let (effective_url, head, response) = http
            .execute_with_tap(url, HttpMethod::Post, headers, body, self.tap.clone())
            .await?;
        if head.status != 201 && head.status != 200 {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
            });
        }

        let location = head
            .location()?
            .ok_or(WebRtcClientError::MissingLocationHeader)?;
        let resource_url = http.scope().resolve(&effective_url, location)?;
        // Arm cleanup before validating optional extensions or reading the SDP body.
        let mut resource = Resource {
            http,
            tap: self.tap.clone(),
            resource_url,
            etag: None,
            layer_url: None,
            cleanup: Some(Handle::current()),
        };
        // A resource proof belongs only to this WHEP resource. Keep the
        // caller's HTTP policy intact for subsequent offers or discovery.
        let mut proofs = head.header_values("WHEP-Resource-Token");
        if !matches!(offer, Some((SessionRole::WhipPublish, _)))
            && let Some(token) = proofs.next()
        {
            if proofs.next().is_some()
                || resource.http.config().auth.is_some()
                || token.len() != 43
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return Err(WebRtcClientError::Protocol(
                    "invalid WHEP resource proof".into(),
                ));
            }
            let mut config = resource.http.config().clone();
            config.auth = Some(ClientAuth::Bearer {
                token: token.to_owned(),
            });
            config.max_redirects = 0;
            resource.http = Arc::new(HttpClient::new(config, &resource.resource_url)?);
        }
        resource.etag = ice_etag(&head)?;
        if let Some(link) = find_link_uri_by_rel(head.header_values("Link"), WHEP_EXT_LAYER_REL) {
            resource.layer_url = Some(resource.http.scope().resolve(&effective_url, &link)?);
        }
        let ice_servers = IceServerConfig::parse_from_link_headers(head.header_values("Link"));
        Ok(Created {
            resource,
            ice_servers,
            response,
        })
    }

    async fn patch_resource(
        &self,
        resource: &Resource<B, T>,
        mime: &str,
        if_match: Option<&str>,
        payload: &str,
    ) -> WebRtcClientResult<(HttpResponseHead, Bytes)> {
        let mut headers = vec![("Content-Type".to_owned(), mime.to_owned())];
        if let Some(etag) = if_match {
            headers.push(("If-Match".to_owned(), etag.to_owned()));
        }
        let (_, head, mut conn) = resource
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Patch,
                headers,
                Bytes::copy_from_slice(payload.as_bytes()),
                self.tap.clone(),
            )
            .await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
            });
        }
        Ok((head, conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?))
    }

    pub(super) async fn patch_sdp_answer(
        &self,
        resource: &Resource<B, T>,
        answer_sdp: &str,
    ) -> WebRtcClientResult<()> {
        self.patch_resource(
            resource,
            MIME_APPLICATION_SDP,
            resource.etag.as_deref(),
            answer_sdp,
        )
        .await?;
        Ok(())
    }

    pub(super) async fn send_trickle_sdpfrag(
        &self,
        resource: &Resource<B, T>,
        sdpfrag: &str,
    ) -> WebRtcClientResult<()> {
        self.emit_sdp_tap("trickle-ice-sdpfrag", TapDir::Tx, sdpfrag, None);
        let (head, body) = self
            .patch_resource(
                resource,
                MIME_APPLICATION_TRICKLE_ICE_SDPFRAG,
                resource.etag.as_deref(),
                sdpfrag,
            )
            .await?;
        if head.status != 204 || head.header("ETag").is_some() || !body.is_empty() {
            return Err(WebRtcClientError::Protocol(
                "invalid Trickle ICE response".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn exchange_ice_restart_http(
        &self,
        resource: &mut Resource<B, T>,
        req_body: String,
    ) -> WebRtcClientResult<String> {
        self.emit_sdp_tap("ice-restart-request", TapDir::Tx, &req_body, None);
        let (head, body) = self
            .patch_resource(
                resource,
                MIME_APPLICATION_TRICKLE_ICE_SDPFRAG,
                // RFC 9725 §4.3.3 and WHEP-05 §4.5.3 require the HTTP wildcard,
                // even when the previous ICE generation has a known strong tag.
                Some("*"),
                &req_body,
            )
            .await?;
        let mut types = head.header_values("Content-Type");
        if head.status != 200
            || !types
                .next()
                .is_some_and(|value| mime_matches(value, MIME_APPLICATION_TRICKLE_ICE_SDPFRAG))
            || types.next().is_some()
        {
            return Err(WebRtcClientError::Protocol(
                "invalid ICE restart response".into(),
            ));
        }
        let new_etag = ice_etag(&head)?
            .filter(|tag| resource.etag.as_ref() != Some(tag))
            .ok_or_else(|| WebRtcClientError::Protocol("ICE restart requires a new ETag".into()))?;
        let kind = "ice-restart-response";
        let answer = decode_sdp(&body, kind, WebRtcClientError::InvalidIceRestartFragment)?;
        if answer.trim().is_empty() {
            return Err(WebRtcClientError::Protocol(
                "empty ICE restart response".into(),
            ));
        }
        resource.etag = Some(new_etag);
        self.emit_sdp_tap(kind, TapDir::Rx, answer, None);
        Ok(answer.to_owned())
    }

    pub(super) async fn select_whep_layer(
        &self,
        resource: &Resource<B, T>,
        rid: Option<&str>,
    ) -> WebRtcClientResult<Option<LayerCommand>> {
        let target_url = match &resource.layer_url {
            Some(u) => u.clone(),
            None => {
                let mut fallback = resource.resource_url.clone();
                let base_path = fallback.path().trim_end_matches('/').to_owned();
                fallback.set_path(&format!("{base_path}/layer"));
                fallback.set_query(None);
                fallback
            }
        };

        let (method, headers, body) = match rid {
            None => (HttpMethod::Delete, Vec::new(), Bytes::new()),
            Some(rid) if rid.trim().is_empty() => {
                return Err(WebRtcClientError::Protocol(
                    "missing layer identifier".into(),
                ));
            }
            Some(rid) => (
                HttpMethod::Patch,
                vec![("Content-Type".to_owned(), MIME_APPLICATION_JSON.to_owned())],
                Bytes::from(json!({ "layer": rid }).to_string()),
            ),
        };

        let (_, head, mut response) = resource
            .http
            .execute_with_tap(&target_url, method, headers, body, self.tap.clone())
            .await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
            });
        }
        // 202 acknowledges receipt only. For a completed update, inspect
        // the bounded JSON reply if present, without retaining the RID.
        let body = match head.status {
            200 => response.collect_body(MAX_SIGNALING_BODY_BYTES).await?,
            204 => Bytes::new(),
            _ => return Ok(None),
        };
        Ok(confirmed_layer(rid, &body))
    }
}

fn confirmed_layer(rid: Option<&str>, body: &[u8]) -> Option<LayerCommand> {
    if !body.is_empty() {
        let json = serde_json::from_slice::<serde_json::Value>(body).ok()?;
        let reply = json.as_object()?;
        // YAMS reports the requested target independently of the still
        // active layer. Automatic selection omits the target entirely.
        match (rid, reply.get("target_layer")) {
            (Some(expected), Some(serde_json::Value::String(actual))) if actual == expected => {}
            (None, None | Some(serde_json::Value::Null))
                if reply
                    .get("available_layers")
                    .is_some_and(serde_json::Value::is_array)
                    && reply
                        .get("switch_count")
                        .is_some_and(serde_json::Value::is_u64) => {}
            _ => return None,
        }
    }
    Some(if rid.is_some() {
        LayerCommand::Fixed
    } else {
        LayerCommand::Auto
    })
}

#[test]
fn layer_confirmation_checks_target_instead_of_the_previous_active_rid() {
    let switching =
        br#"{"active_layer":"h","target_layer":"l","available_layers":["l","h"],"switch_count":0}"#;
    let auto = br#"{"active_layer":"l","available_layers":["l","h"],"switch_count":1}"#;
    assert_eq!(
        confirmed_layer(Some("l"), switching),
        Some(LayerCommand::Fixed)
    );
    assert_eq!(confirmed_layer(Some("h"), switching), None);
    assert_eq!(confirmed_layer(None, switching), None);
    assert_eq!(confirmed_layer(None, auto), Some(LayerCommand::Auto));
    assert_eq!(confirmed_layer(Some("l"), auto), None);
    assert_eq!(confirmed_layer(Some("l"), b""), Some(LayerCommand::Fixed));
    assert_eq!(confirmed_layer(None, b""), Some(LayerCommand::Auto));
    assert_eq!(confirmed_layer(None, br#"{}"#), None);
    assert_eq!(confirmed_layer(Some("l"), b"broken"), None);
}

pub(super) fn build_trickle_sdpfrag<T: WireTap>(
    engine: &WebRtcClientEngine<T>,
    candidates: Vec<Candidate>,
) -> String {
    engine
        .negotiated()
        .local_ice
        .trickle_fragment(engine.ice(), candidates)
        .to_sdpfrag_string()
}
