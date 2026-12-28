//! One ordered, bounded signaling mailbox per prepared WebRTC dispatcher.
mod handoff;
pub mod server;

pub use handoff::{OpenHandoff, ReplyBytes};

use server::{Call, Command, Lease, Responder};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant, timeout_at},
};

use stream_types::LayerSelection;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use server_utils::auth::{AuthorizedRequest, PlayIntent, PublishIntent, ResourceIntent};

#[yams_diagnostics::with_context]
#[derive(Debug, Error)]
pub enum WebRtcSignalingError {
    #[error("signaling service unavailable")]
    Unavailable,
    #[context]
    #[error("media source unavailable")]
    SourceUnavailable,
    #[error("signaling mutation outcome unknown")]
    OutcomeUnknown,
    #[error("resource access forbidden")]
    Forbidden,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    PreconditionFailed(String),
    #[error("{0}")]
    PreconditionRequired(String),
    #[context]
    #[error("invalid or incompatible SDP")]
    InvalidDescription,
    #[context]
    #[error("session signaling failed")]
    Internal,
}

impl yams_diagnostics::Diagnostic for WebRtcSignalingError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        use yams_diagnostics::reason;
        Some(match self {
            Self::Unavailable => reason!("signaling.unavailable"),
            Self::SourceUnavailable(error) => error.diagnostic_or("signaling.source_unavailable"),
            Self::OutcomeUnknown => reason!("signaling.outcome_unknown"),
            Self::Forbidden => reason!("signaling.forbidden"),
            Self::BadRequest(_) => reason!("signaling.bad_request"),
            Self::NotFound(_) => reason!("signaling.not_found"),
            Self::Conflict(_) => reason!("signaling.conflict"),
            Self::PreconditionFailed(_) => reason!("signaling.precondition_failed"),
            Self::PreconditionRequired(_) => reason!("signaling.precondition_required"),
            Self::InvalidDescription(error) => error.diagnostic_or("webrtc.sdp"),
            Self::Internal(error) => error.diagnostic_or("signaling.internal"),
        })
    }
}

#[derive(Clone)]
pub struct WhipPublishRequest {
    pub authorization: AuthorizedRequest<PublishIntent>,
    pub offer_sdp: String,
}

#[derive(Clone)]
pub struct WhipPublishResponse {
    pub session_id: String,
    pub answer_sdp: String,
    pub etag: String,
}

#[derive(Clone)]
pub struct WhepPlayRequest {
    pub authorization: AuthorizedRequest<PlayIntent>,
    /// End a partial session when an unannounced, requested track appears.
    /// A fresh offer still requires full authorization and negotiation.
    pub follow_tracks: bool,
    /// `Some(offer)` for standard client-offer WHEP; `None` for empty-POST server-offer WHEP.
    pub offer_sdp: Option<String>,
}

#[derive(Clone)]
pub struct WhepPlayResponse {
    pub session_id: String,
    /// Answer SDP (when client sent Offer) or Server Offer SDP (when client sent empty POST).
    pub sdp: String,
    pub etag: String,
    /// Whether the upstream stream exposes Simulcast layers selectable via `/layer`.
    pub has_simulcast: bool,
}

#[derive(Clone)]
pub enum WebRtcPatchPayload {
    /// `Content-Type: application/trickle-ice-sdpfrag` (Trickle ICE or ICE Restart).
    TrickleIceSdpFrag(String),
    /// WebSocket JSON trickle command. Its optional ifMatch is a session token,
    /// independent of the HTTP If-Match grammar and wildcard semantics.
    WebSocketTrickle(String),
    /// `Content-Type: application/sdp` (Client Answer SDP completing empty-POST WHEP).
    AnswerSdp(String),
}

#[derive(Clone)]
pub struct WebRtcPatchSessionRequest {
    pub decision: MutationDecision,
    pub authorization: AuthorizedRequest<ResourceIntent>,
    /// Original HTTP field value (with entity-tag quotes), or the WebSocket
    /// command's optional ifMatch value for a WebSocketTrickle payload.
    pub if_match: Option<String>,
    pub payload: WebRtcPatchPayload,
}

#[derive(Clone)]
pub enum WebRtcPatchSessionResponse {
    /// `204 No Content` (Trickle ICE candidates accepted or WHEP Answer SDP applied).
    NoContent,
    /// `200 OK` with `application/trickle-ice-sdpfrag` and updated `ETag` (ICE Restart).
    IceRestart { sdpfrag: String, new_etag: String },
}

#[derive(Debug, Clone)]
pub struct WebRtcDeleteSessionRequest {
    pub decision: MutationDecision,
    pub authorization: AuthorizedRequest<ResourceIntent>,
}

#[derive(Debug, Clone)]
pub struct WebRtcDeleteSessionResponse {
    pub deleted: bool,
}

#[derive(Debug, Clone)]
pub struct WebRtcSelectLayerRequest {
    pub decision: MutationDecision,
    pub authorization: AuthorizedRequest<ResourceIntent>,
    pub layer: LayerSelection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebRtcSelectLayerResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_layer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_layer: Option<String>,
    pub available_layers: Vec<String>,
    pub switch_count: u64,
}

// These messages can carry SDP, ICE credentials or If-Match. A diagnostic
// may identify a failed message, but must never render its signaling payload.
macro_rules! opaque_signaling_debug {
    ($($ty:ident),+ $(,)?) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )+};
}
opaque_signaling_debug!(
    WhipPublishRequest,
    WhipPublishResponse,
    WhepPlayRequest,
    WhepPlayResponse,
    WebRtcPatchPayload,
    WebRtcPatchSessionRequest,
    WebRtcPatchSessionResponse,
);

#[derive(Clone)]
struct Lane {
    slots: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Lane {
    fn new(slots: usize, bytes: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(slots)),
            bytes: Arc::new(Semaphore::new(bytes)),
        }
    }

    fn acquire(&self, size: usize) -> Result<Lease, WebRtcSignalingError> {
        let count = u32::try_from(size).map_err(|_| WebRtcSignalingError::Unavailable)?;
        Ok(Lease {
            _slot: self
                .slots
                .clone()
                .try_acquire_owned()
                .map_err(|_| WebRtcSignalingError::Unavailable)?,
            _bytes: self
                .bytes
                .clone()
                .try_acquire_many_owned(count)
                .map_err(|_| WebRtcSignalingError::Unavailable)?,
        })
    }
}

#[derive(Clone)]
pub struct WebRtcSignaling {
    tx: mpsc::Sender<Command>,
    open: Lane,
    control: Lane,
    close: Lane,
    replies: Arc<Semaphore>,
}

fn deadline<T>(request: &AuthorizedRequest<T>) -> Instant {
    let limit = request.meta().received_at + Duration::from_secs(10);
    request.grant().expires_at.map_or(limit, |t| t.min(limit))
}

/// One control operation shares this decision between its caller and responder.
/// A timeout, caller shutdown or closed reply must all race the same commit.
#[derive(Clone, Debug, Default)]
pub struct MutationDecision(Arc<AtomicU8>);

impl MutationDecision {
    const QUEUED: u8 = 0;
    const STARTED: u8 = 1;
    const ABANDONED: u8 = 2;

    fn begin(&self) -> bool {
        self.0
            .compare_exchange(
                Self::QUEUED,
                Self::STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Stop waiting and prevent a queued mutation. Once the owner has started
    /// committing, the caller cannot assume that retrying is safe.
    pub fn abandon(&self) -> WebRtcSignalingError {
        match self.0.compare_exchange(
            Self::QUEUED,
            Self::ABANDONED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Err(Self::STARTED) => WebRtcSignalingError::OutcomeUnknown,
            _ => WebRtcSignalingError::Unavailable,
        }
    }
}

impl WebRtcSignaling {
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    async fn dispatch<R, T>(
        &self,
        lane: &Lane,
        deadline: Instant,
        request: R,
        bytes: usize,
        command: fn(Call<R, T>) -> Command,
        decision: MutationDecision,
    ) -> Result<T, WebRtcSignalingError> {
        if deadline <= Instant::now() {
            return Err(WebRtcSignalingError::Unavailable);
        }
        let (tx, rx) = oneshot::channel();
        let responder = Responder {
            request_span: tracing::Span::current(),
            tx,
            decision: decision.clone(),
            deadline,
            _lease: lane.acquire(bytes)?,
            replies: self.replies.clone(),
        };
        self.tx
            .try_send(command(Call { request, responder }))
            .map_err(|_| WebRtcSignalingError::Unavailable)?;
        match timeout_at(deadline, rx).await {
            Ok(Ok(reply)) => reply,
            _ => Err(decision.abandon()),
        }
    }

    pub async fn publish(
        &self,
        req: WhipPublishRequest,
    ) -> Result<OpenHandoff<WhipPublishResponse>, WebRtcSignalingError> {
        let bytes = req.offer_sdp.len();
        self.dispatch(
            &self.open,
            deadline(&req.authorization),
            req,
            bytes,
            Command::Publish,
            MutationDecision::default(),
        )
        .await
    }

    pub async fn play(
        &self,
        req: WhepPlayRequest,
    ) -> Result<OpenHandoff<WhepPlayResponse>, WebRtcSignalingError> {
        let bytes = req.offer_sdp.as_ref().map_or(0, String::len);
        self.dispatch(
            &self.open,
            deadline(&req.authorization),
            req,
            bytes,
            Command::Play,
            MutationDecision::default(),
        )
        .await
    }

    pub async fn patch(
        &self,
        req: WebRtcPatchSessionRequest,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let bytes = match &req.payload {
            WebRtcPatchPayload::TrickleIceSdpFrag(text)
            | WebRtcPatchPayload::WebSocketTrickle(text)
            | WebRtcPatchPayload::AnswerSdp(text) => text.len(),
        } + req.if_match.as_ref().map_or(0, String::len)
            + req.authorization.payload().session_id.len();
        let decision = req.decision.clone();
        self.dispatch(
            &self.control,
            deadline(&req.authorization),
            req,
            bytes,
            Command::Patch,
            decision,
        )
        .await
    }

    pub async fn select_layer(
        &self,
        req: WebRtcSelectLayerRequest,
    ) -> Result<WebRtcSelectLayerResponse, WebRtcSignalingError> {
        let bytes = req.authorization.payload().session_id.len()
            + match &req.layer {
                LayerSelection::Auto => 0,
                LayerSelection::Fixed(id) => id.as_str().len(),
            };
        let decision = req.decision.clone();
        self.dispatch(
            &self.control,
            deadline(&req.authorization),
            req,
            bytes,
            Command::SelectLayer,
            decision,
        )
        .await
    }

    pub async fn delete(
        &self,
        req: WebRtcDeleteSessionRequest,
    ) -> Result<WebRtcDeleteSessionResponse, WebRtcSignalingError> {
        let bytes = req.authorization.payload().session_id.len();
        let decision = req.decision.clone();
        self.dispatch(
            &self.close,
            deadline(&req.authorization),
            req,
            bytes,
            Command::Delete,
            decision,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_timeout_prevents_commit_and_committed_timeout_is_unknown() {
        for commit_first in [false, true] {
            let (tx, _rx) = oneshot::channel();
            let decision = MutationDecision::default();
            let responder = Responder::<()> {
                request_span: tracing::Span::none(),
                tx,
                decision: decision.clone(),
                deadline: Instant::now() + Duration::from_secs(1),
                _lease: Lane::new(1, 1).acquire(0).unwrap(),
                replies: Arc::new(Semaphore::new(1)),
            };
            if commit_first {
                assert!(responder.begin_mutation());
                assert!(matches!(
                    decision.abandon(),
                    WebRtcSignalingError::OutcomeUnknown
                ));
            } else {
                assert!(matches!(
                    decision.abandon(),
                    WebRtcSignalingError::Unavailable
                ));
            }
            assert!(!responder.begin_mutation());
            assert_eq!(
                matches!(decision.abandon(), WebRtcSignalingError::OutcomeUnknown),
                commit_first
            );
        }
    }

    #[test]
    fn diagnostics_omit_sdp_and_ice_material() {
        let marker = "private-wire-data";
        let patch = WebRtcPatchPayload::AnswerSdp(marker.into());
        let answer = WhipPublishResponse {
            session_id: "session".into(),
            answer_sdp: marker.into(),
            etag: marker.into(),
        };
        let restart = WebRtcPatchSessionResponse::IceRestart {
            sdpfrag: marker.into(),
            new_etag: marker.into(),
        };
        assert!(!format!("{patch:?} {answer:?} {restart:?}").contains(marker));
    }
}
