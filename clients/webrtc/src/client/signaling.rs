//! HTTP signaling and ownership of the remote WHIP/WHEP resource.
use std::{sync::Arc, time::Instant};

use client_utils::{
    http::{HttpClientBackend, HttpClientConnection, HttpMethod, HttpResponseHead},
    tap::{TapDir, TapEvent, TapSignalingEvent, WireTap},
};
use iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;
use serde_json::json;
use tokio::{runtime::Handle, task::JoinHandle, time};
use tokio_util::bytes::Bytes;
use url::Url;
use webrtc_formats::sdp_extension::{rfc8445::Candidate, rfc8840::TrickleIceSdpFrag};
use webrtc_proto::types::{IceServerConfig, find_link_uri_by_rel};

use super::{IceTransportPolicy, WebRtcClient};
use crate::{
    engine::WebRtcClientEngine,
    errors::{WebRtcClientError, WebRtcClientResult},
};

const MIME_APPLICATION_SDP: &str = "application/sdp";
const MIME_APPLICATION_JSON: &str = "application/json";
const WHEP_EXT_LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";
pub(super) const MAX_SIGNALING_BODY_BYTES: usize = 256 * 1024;

/// A successful POST allocates a resource as soon as its Location is known,
/// even if reading the body or negotiating SDP subsequently fails.
pub(super) struct Resource {
    resource_url: Url,
    etag: Option<String>,
    layer_url: Option<Url>,
    delete: Option<Box<dyn FnOnce() -> JoinHandle<()> + Send + Sync>>,
}

impl Resource {
    /// Await normal cleanup. If this future is cancelled, the bounded request
    /// continues in its own task and Drop cannot send a second DELETE.
    pub(super) async fn close(mut self) {
        if let Some(delete) = self.delete.take() {
            let _ = delete().await;
        }
    }
}

impl Drop for Resource {
    fn drop(&mut self) {
        if let Some(delete) = self.delete.take() {
            drop(delete());
        }
    }
}

pub(super) struct Created<C> {
    pub(super) resource: Resource,
    pub(super) ice_servers: Vec<IceServerConfig>,
    pub(super) response: C,
}

impl<B: HttpClientBackend, T: WireTap> WebRtcClient<B, T> {
    pub(super) fn emit_sdp_tap(&self, kind: &'static str, direction: TapDir, sdp_text: &str) {
        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::Sdp {
                    kind,
                    direction,
                    sdp_text: Arc::from(sdp_text),
                }),
            );
        }
    }

    pub(super) async fn discover_ice_servers(
        &self,
        url: &Url,
    ) -> WebRtcClientResult<Vec<IceServerConfig>> {
        let need_preflight = self.config.preflight_options
            || (self.config.transport_policy == IceTransportPolicy::RelayOnly
                && self.config.ice_servers.is_empty());
        if !need_preflight {
            return Ok(Vec::new());
        }

        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                url,
                HttpMethod::Options,
                Vec::new(),
                Bytes::new(),
                self.tap.clone(),
            )
            .await?;
        let _ = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await;
        if !(200..300).contains(&head.status) {
            return Ok(Vec::new());
        }
        Ok(IceServerConfig::parse_from_link_headers(
            head.header_values("Link"),
        ))
    }

    pub(super) async fn post_sdp_offer(
        &self,
        url: &Url,
        offer_sdp: Option<&str>,
    ) -> WebRtcClientResult<Created<impl HttpClientConnection>> {
        let mut headers = vec![("Accept".to_owned(), MIME_APPLICATION_SDP.to_owned())];
        let body = match offer_sdp {
            Some(sdp) => {
                headers.push(("Content-Type".to_owned(), MIME_APPLICATION_SDP.to_owned()));
                Bytes::copy_from_slice(sdp.as_bytes())
            }
            None => Bytes::new(),
        };

        let (effective_url, head, mut conn) = self
            .http
            .execute_with_tap(url, HttpMethod::Post, headers, body, self.tap.clone())
            .await?;
        if head.status != 201 && head.status != 200 {
            let body = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }

        let location = head
            .header("Location")
            .ok_or(WebRtcClientError::MissingLocationHeader)?;
        let resource_url = effective_url.join(location)?;
        let etag = head.header("ETag").map(ToOwned::to_owned);
        let ice_servers = IceServerConfig::parse_from_link_headers(head.header_values("Link"));
        let layer_url = find_link_uri_by_rel(head.header_values("Link"), WHEP_EXT_LAYER_REL)
            .and_then(|u| effective_url.join(&u).ok());

        let url = resource_url.clone();
        let http = self.http.clone();
        let tap = self.tap.clone();
        let runtime = Handle::current();
        let delete = Box::new(move || {
            runtime.spawn(async move {
                let request =
                    http.execute_with_tap(&url, HttpMethod::Delete, Vec::new(), Bytes::new(), tap);
                // A stalled peer must not prevent local teardown. Only the
                // response status matters here. The connection is not reused.
                match time::timeout(http.config().connect_timeout, request).await {
                    Ok(Ok((_, head, _))) if (200..300).contains(&head.status) => {}
                    Ok(Ok((_, head, _))) => {
                        tracing::debug!(status = head.status, "session DELETE rejected")
                    }
                    Ok(Err(error)) => tracing::debug!(%error, "session DELETE failed"),
                    Err(_) => tracing::debug!("session DELETE timed out"),
                }
            })
        });
        Ok(Created {
            resource: Resource {
                resource_url,
                etag,
                layer_url,
                delete: Some(delete),
            },
            ice_servers,
            response: conn,
        })
    }

    async fn patch_resource(
        &self,
        resource: &Resource,
        mime: &str,
        if_match: Option<&str>,
        payload: &str,
    ) -> WebRtcClientResult<(HttpResponseHead, Bytes)> {
        let mut headers = vec![("Content-Type".to_owned(), mime.to_owned())];
        if let Some(etag) = if_match {
            headers.push(("If-Match".to_owned(), etag.to_owned()));
        }
        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                &resource.resource_url,
                HttpMethod::Patch,
                headers,
                Bytes::copy_from_slice(payload.as_bytes()),
                self.tap.clone(),
            )
            .await?;
        let body = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
        }
        Ok((head, body))
    }

    pub(super) async fn patch_sdp_answer(
        &self,
        resource: &Resource,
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

    pub(super) async fn send_trickle_sdpfrag(&self, resource: &Resource, sdpfrag: &str) {
        self.emit_sdp_tap("trickle-ice-sdpfrag", TapDir::Tx, sdpfrag);
        // Regular Trickle ICE updates are best effort. A failed restart or
        // server-offer answer must instead be reported to the caller.
        if let Err(WebRtcClientError::UnexpectedHttpStatus { status, .. }) = self
            .patch_resource(
                resource,
                MIME_APPLICATION_TRICKLE_ICE_SDPFRAG,
                resource.etag.as_deref(),
                sdpfrag,
            )
            .await
        {
            tracing::debug!(status, "Trickle ICE PATCH failed, continuing session");
        }
    }

    pub(super) async fn exchange_ice_restart_http(
        &self,
        resource: &mut Resource,
        req_body: String,
    ) -> WebRtcClientResult<String> {
        self.emit_sdp_tap("ice-restart-request", TapDir::Tx, &req_body);
        let (head, body) = self
            .patch_resource(
                resource,
                MIME_APPLICATION_TRICKLE_ICE_SDPFRAG,
                resource.etag.as_deref().or(Some("*")),
                &req_body,
            )
            .await?;
        if let Some(new_etag) = head.header("ETag") {
            resource.etag = Some(new_etag.to_owned());
        }
        let answer = String::from_utf8_lossy(&body).into_owned();
        if !answer.trim().is_empty() {
            self.emit_sdp_tap("ice-restart-response", TapDir::Rx, &answer);
        }
        Ok(answer)
    }

    pub(super) async fn select_whep_layer(
        &self,
        resource: &Resource,
        rid: &str,
    ) -> WebRtcClientResult<()> {
        let target_url = match &resource.layer_url {
            Some(u) => u.clone(),
            None => {
                let mut fallback = resource.resource_url.clone();
                let base_path = fallback.path().trim_end_matches('/').to_owned();
                fallback.set_path(&format!("{base_path}/layer"));
                fallback
            }
        };

        let is_auto = rid.trim().is_empty() || rid.eq_ignore_ascii_case("auto");
        let (method, headers, body) = if is_auto {
            (HttpMethod::Delete, Vec::new(), Bytes::new())
        } else {
            let payload = json!({ "encodingId": rid }).to_string();
            (
                HttpMethod::Post,
                vec![("Content-Type".to_owned(), MIME_APPLICATION_JSON.to_owned())],
                Bytes::from(payload),
            )
        };

        let (_, head, mut conn) = self
            .http
            .execute_with_tap(&target_url, method, headers, body, self.tap.clone())
            .await?;
        let resp_body = conn.collect_body(MAX_SIGNALING_BODY_BYTES).await?;
        if !(200..300).contains(&head.status) {
            return Err(WebRtcClientError::UnexpectedHttpStatus {
                status: head.status,
                reason: head.reason,
                body: String::from_utf8_lossy(&resp_body).into_owned(),
            });
        }
        Ok(())
    }
}

pub(super) fn build_trickle_sdpfrag<T: WireTap>(
    engine: &WebRtcClientEngine<T>,
    candidates: Vec<Candidate>,
) -> String {
    let mid = engine
        .negotiated()
        .video
        .as_ref()
        .map(|v| v.mid.clone())
        .or_else(|| engine.negotiated().audio.as_ref().map(|a| a.mid.clone()))
        .unwrap_or_else(|| "0".to_owned());
    TrickleIceSdpFrag {
        ice_ufrag: Some(engine.ice().local_ufrag().to_owned()),
        ice_pwd: Some(engine.ice().local_pwd().to_owned()),
        mid: Some(mid),
        candidates,
        end_of_candidates: false,
    }
    .to_sdpfrag_string()
}
