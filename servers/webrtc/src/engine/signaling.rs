//! HTTP PATCH preconditions, ICE trickle/restart and the server-offer WHEP answer.
use ice_formats::IceIfMatch;
use std::time::Instant;
use webrtc_signaling::{WebRtcPatchSessionResponse, WebRtcSignalingError};
use wire_codec::TextInspect;
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{
    dtls::DtlsSession,
    negotiate::{NegotiatedSession, SessionRole, apply_whep_answer},
};
use webrtc_formats::sdp_extension::rfc8122::SetupRole;

use super::{TransportInput, WebRtcPeerEngine, WebRtcPeerEvent, tracks};

fn optional_session_token(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_matches('"'))
}

pub(crate) enum IcePatchCondition<'a> {
    Http(Option<&'a str>),
    WebSocket(Option<&'a str>),
}

impl IcePatchCondition<'_> {
    fn check(self, current: &str, restart: bool) -> Result<(), WebRtcSignalingError> {
        let matches = match self {
            // RFC 9725 §4.3 and WHEP-05 §4.5. Incremental candidates must
            // select this generation. A restart can also match the resource
            // itself with the wildcard required of HTTP clients.
            Self::Http(Some(value)) => IceIfMatch::parse_text(value).is_ok_and(|condition| {
                condition.matches_strong(current) || (restart && condition.is_wildcard())
            }),
            Self::Http(None) => {
                return Err(WebRtcSignalingError::PreconditionRequired(
                    "ICE PATCH requires If-Match".into(),
                ));
            }
            // The JSON extension accepts a bare session token and requires
            // it only for restart. It has no HTTP wildcard restart semantics.
            Self::WebSocket(value) => match optional_session_token(value) {
                None if restart => {
                    return Err(WebRtcSignalingError::PreconditionRequired(
                        "ICE restart requires ifMatch".into(),
                    ));
                }
                None => true,
                Some("*") => !restart,
                Some(tag) => tag == current,
            },
        };
        if !matches {
            return Err(WebRtcSignalingError::PreconditionFailed(
                "ICE generation mismatch".into(),
            ));
        }
        Ok(())
    }
}

impl WebRtcPeerEngine {
    pub(crate) fn handle_trickle(
        &mut self,
        now: Instant,
        condition: IcePatchCondition<'_>,
        body: &str,
        authorize_restart: impl FnOnce() -> Result<(), WebRtcSignalingError>,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let frag = self
            .negotiated
            .local_ice
            .parse_remote_fragment(body)
            .ctx(WebRtcSignalingError::InvalidDescription, |e| {
                frame!("ice.trickle", bytes = body.len()).with_reason(e.diagnostic())
            })?;

        let cur_rem_ufrag = self.negotiated.remote_ufrag.as_str();
        let cur_rem_pwd = self.negotiated.remote_pwd.as_str();

        let credentials = frag.credentials.into_effective();
        let ufrag_changed = credentials
            .ice_ufrag
            .as_deref()
            .is_some_and(|u| !cur_rem_ufrag.is_empty() && u != cur_rem_ufrag);
        let pwd_changed = credentials
            .ice_pwd
            .as_deref()
            .is_some_and(|p| !cur_rem_pwd.is_empty() && p != cur_rem_pwd);

        if ufrag_changed != pwd_changed {
            return Err(WebRtcSignalingError::BadRequest(
                "ICE restart requires both updated ice-ufrag and ice-pwd".into(),
            ));
        }

        let restart = ufrag_changed && pwd_changed;
        if restart {
            authorize_restart()?;
        }
        condition.check(self.transport.ice().local_ufrag(), restart)?;

        if restart {
            let new_rem_ufrag = credentials.ice_ufrag.expect("checked Some");
            let new_rem_pwd = credentials.ice_pwd.expect("checked Some");

            let new_creds = self.transport.begin_restart(now, None);
            self.negotiated.remote_ufrag = new_rem_ufrag;
            self.negotiated.remote_pwd = new_rem_pwd;
            self.negotiated.remote_candidates = frag.candidates;

            self.events
                .push_back(WebRtcPeerEvent::UfragRotated(new_creds.ufrag.clone()));
            self.obs.on_ice_restarted();
            self.obs.on_signaling_updated(&self.negotiated);
            self.apply_remote_ice(now)?;

            let resp_frag = self
                .negotiated
                .local_ice
                .restart_fragment(self.transport.ice());

            Ok(WebRtcPatchSessionResponse::IceRestart {
                sdpfrag: resp_frag.to_sdpfrag_string(),
                new_etag: new_creds.ufrag,
            })
        } else {
            if !frag.candidates.is_empty() {
                self.drive_transport(now, TransportInput::Candidates(&frag.candidates))
                    .ctx(WebRtcSignalingError::Internal, |e| {
                        frame!("webrtc.trickle", candidates = frag.candidates.len())
                            .with_reason(e.diagnostic())
                    })?;
            }
            Ok(WebRtcPatchSessionResponse::NoContent)
        }
    }

    pub(crate) fn expects_whep_answer(&self) -> bool {
        self.role == SessionRole::WhepPlay && self.negotiated.remote_ufrag.is_empty()
    }

    // Preparing the answer is read-only. The driver checks its accepted track
    // subset against the original subscription before any transport changes.
    pub(crate) fn prepare_answer(
        &self,
        if_match: Option<&str>,
        answer_sdp: &str,
    ) -> Result<NegotiatedSession, WebRtcSignalingError> {
        if !self.expects_whep_answer() {
            return Err(WebRtcSignalingError::BadRequest(
                "session does not expect an SDP answer".into(),
            ));
        }
        if let Some(tag) = optional_session_token(if_match)
            && tag != "*"
            && tag != self.transport.ice().local_ufrag()
        {
            return Err(WebRtcSignalingError::PreconditionFailed(
                "ETag mismatch".into(),
            ));
        }

        let mut accepted = self.negotiated.clone();
        apply_whep_answer(&mut accepted, answer_sdp)
            .ctx(WebRtcSignalingError::InvalidDescription, |e| {
                frame!("whep.answer", bytes = answer_sdp.len()).with_reason(e.diagnostic())
            })?;
        super::validate_media(&accepted).at(WebRtcSignalingError::InvalidDescription)?;
        Ok(accepted)
    }

    pub(crate) fn commit_answer(
        &mut self,
        now: Instant,
        accepted: NegotiatedSession,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let egress = self
            .egress
            .prepare_answer(&accepted)
            .at(WebRtcSignalingError::InvalidDescription)?;
        let outbound_rtx = tracks::outbound_rtx(&accepted)
            .ctx(WebRtcSignalingError::InvalidDescription, |_| {
                frame!("whep.rtx").with_reason(reason!("webrtc.invalid_rtx"))
            })?;
        let replacement = if accepted.dtls_setup == SetupRole::Active && self.is_dtls_server() {
            Some(
                DtlsSession::new_client(self.cert_for_reinit.clone(), now)
                    .ctx(WebRtcSignalingError::Internal, |e| {
                        frame!("whep.dtls_client").with_reason(e.diagnostic())
                    })?,
            )
        } else {
            None
        };
        self.transport
            .set_answer(accepted.remote_fingerprint.clone(), replacement)
            .ctx(WebRtcSignalingError::Internal, |e| {
                frame!("whep.commit_answer").with_reason(e.diagnostic())
            })?;
        self.negotiated = accepted;
        if self.negotiated.datachannel.is_none() {
            self.sctp = None;
            self.sctp_drain_pending = None;
        }
        self.mux_engine.set_rtcp_rsize(self.negotiated.rtcp_rsize);
        tracks::register_local_tracks(&mut self.mux_engine, &self.negotiated, outbound_rtx);
        self.egress.commit_answer(egress, &self.obs);
        self.obs.on_signaling_updated(&self.negotiated);
        self.apply_remote_ice(now)?;
        Ok(WebRtcPatchSessionResponse::NoContent)
    }

    fn apply_remote_ice(&mut self, now: Instant) -> Result<(), WebRtcSignalingError> {
        let candidates = self.negotiated.remote_candidates.clone();
        self.drive_transport(
            now,
            TransportInput::RemoteIce {
                ufrag: self.negotiated.remote_ufrag.clone(),
                pwd: self.negotiated.remote_pwd.clone(),
                candidates: &candidates,
            },
        )
        .ctx(WebRtcSignalingError::Internal, |e| {
            frame!("webrtc.remote_ice", candidates = candidates.len()).with_reason(e.diagnostic())
        })
    }
}
