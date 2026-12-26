//! HTTP PATCH preconditions, ICE trickle/restart and the server-offer WHEP answer.
use ice_formats::IceMode;
use std::time::Instant;
use webrtc_signaling::{WebRtcPatchSessionResponse, WebRtcSignalingError};
use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{
    dtls::DtlsSession,
    negotiate::{NegotiatedSession, SessionRole, apply_whep_answer},
};
use webrtc_formats::sdp_extension::{rfc8122::SetupRole, rfc8840::TrickleIceSdpFrag};

use super::{TransportInput, WebRtcPeerEngine, WebRtcPeerEvent, tracks};

fn normalize_etag(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_matches('"'))
}

impl WebRtcPeerEngine {
    pub(crate) fn handle_trickle(
        &mut self,
        now: Instant,
        if_match: Option<&str>,
        body: &str,
        authorize_restart: impl FnOnce() -> Result<(), WebRtcSignalingError>,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let normalized_if_match = normalize_etag(if_match);
        let frag = TrickleIceSdpFrag::parse(body)
            .ctx(WebRtcSignalingError::InvalidDescription, |e| {
                frame!("ice.trickle", bytes = body.len()).with_reason(e.diagnostic())
            })?;

        let cur_rem_ufrag = self.negotiated.remote_ufrag.as_str();
        let cur_rem_pwd = self.negotiated.remote_pwd.as_str();

        let ufrag_changed = frag
            .ice_ufrag
            .as_deref()
            .is_some_and(|u| !cur_rem_ufrag.is_empty() && u != cur_rem_ufrag);
        let pwd_changed = frag
            .ice_pwd
            .as_deref()
            .is_some_and(|p| !cur_rem_pwd.is_empty() && p != cur_rem_pwd);

        if ufrag_changed != pwd_changed {
            return Err(WebRtcSignalingError::BadRequest(
                "ICE restart requires both updated ice-ufrag and ice-pwd".into(),
            ));
        }

        if ufrag_changed && pwd_changed {
            authorize_restart()?;
            match normalized_if_match {
                None => {
                    return Err(WebRtcSignalingError::PreconditionRequired(
                        "ICE restart requires If-Match header".into(),
                    ));
                }
                Some("*") => {
                    return Err(WebRtcSignalingError::PreconditionFailed(
                        "wildcard If-Match is not allowed for ICE restart".into(),
                    ));
                }
                Some(tag) if tag != self.transport.ice().local_ufrag() => {
                    return Err(WebRtcSignalingError::PreconditionFailed(
                        "ETag mismatch".into(),
                    ));
                }
                Some(_) => {}
            }

            let new_rem_ufrag = frag.ice_ufrag.expect("checked Some");
            let new_rem_pwd = frag.ice_pwd.expect("checked Some");

            let new_creds = self.transport.begin_restart(now, None);
            self.negotiated.remote_ufrag = new_rem_ufrag;
            self.negotiated.remote_pwd = new_rem_pwd;
            self.negotiated.remote_candidates = frag.candidates;

            self.events
                .push_back(WebRtcPeerEvent::UfragRotated(new_creds.ufrag.clone()));
            self.obs.on_ice_restarted();
            self.obs.on_signaling_updated(&self.negotiated);
            self.apply_remote_ice(now)?;

            let mid = self
                .negotiated
                .video
                .as_ref()
                .map(|v| v.mid.clone())
                .or_else(|| self.negotiated.audio.as_ref().map(|a| a.mid.clone()))
                .or(frag.mid)
                .unwrap_or_else(|| "0".to_owned());
            let resp_frag = TrickleIceSdpFrag {
                ice_ufrag: Some(new_creds.ufrag.clone()),
                ice_pwd: Some(new_creds.pwd),
                mid: Some(mid),
                candidates: self.transport.ice().local_candidates().cloned().collect(),
                end_of_candidates: self.transport.ice().mode() == IceMode::Lite,
            };

            Ok(WebRtcPatchSessionResponse::IceRestart {
                sdpfrag: resp_frag.to_sdpfrag_string(),
                new_etag: new_creds.ufrag,
            })
        } else {
            if let Some(tag) = normalized_if_match
                && tag != "*"
                && tag != self.transport.ice().local_ufrag()
            {
                return Err(WebRtcSignalingError::PreconditionFailed(
                    "ETag mismatch".into(),
                ));
            }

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
        if let Some(tag) = normalize_etag(if_match)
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
        self.egress.retain_accepted(&self.negotiated, &self.obs);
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
