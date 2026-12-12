//! HTTP PATCH preconditions, ICE trickle/restart and the server-offer WHEP answer.
use std::time::Instant;

use crate::{
    dtls::DtlsSession,
    negotiate::{SessionRole, apply_whep_answer},
};
use server_utils::contracts::webrtc::{
    IceMode, WebRtcPatchPayload, WebRtcPatchSessionResponse, WebRtcSignalingError,
};
use webrtc_formats::sdp_extension::{rfc8122::SetupRole, rfc8840::TrickleIceSdpFrag};

use super::{TransportInput, WebRtcPeerEngine, WebRtcPeerEvent, tracks};

impl WebRtcPeerEngine {
    /// Process a WHIP/WHEP HTTP `PATCH` payload (Trickle ICE, ICE Restart, or WHEP SDP Answer).
    pub fn handle_patch(
        &mut self,
        now: Instant,
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let normalized_if_match = if_match
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s == "*" {
                    "*".to_owned()
                } else {
                    s.trim_matches('"').to_owned()
                }
            });

        match payload {
            WebRtcPatchPayload::TrickleIceSdpFrag(body) => {
                let frag =
                    TrickleIceSdpFrag::parse(&body).map_err(WebRtcSignalingError::BadRequest)?;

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
                    match normalized_if_match.as_deref() {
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
                    let old_local_ufrag = self.transport.ice().local_ufrag().to_owned();

                    let new_creds = self.transport.begin_restart(now, None);
                    self.negotiated.remote_ufrag = new_rem_ufrag;
                    self.negotiated.remote_pwd = new_rem_pwd;
                    self.negotiated.remote_candidates = frag.candidates;

                    self.events
                        .push_back(WebRtcPeerEvent::UfragRotated(new_creds.ufrag.clone()));
                    self.obs.on_ice_restarted(
                        &old_local_ufrag,
                        &new_creds.ufrag,
                        &self.negotiated.remote_ufrag,
                    );
                    self.obs
                        .on_signaling_updated(&new_creds.ufrag, &self.negotiated);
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
                    if let Some(ref tag) = normalized_if_match
                        && tag != "*"
                        && tag != self.transport.ice().local_ufrag()
                    {
                        return Err(WebRtcSignalingError::PreconditionFailed(
                            "ETag mismatch".into(),
                        ));
                    }

                    if !frag.candidates.is_empty() {
                        self.drive_transport(now, TransportInput::Candidates(&frag.candidates))
                            .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))?;
                    }
                    Ok(WebRtcPatchSessionResponse::NoContent)
                }
            }
            WebRtcPatchPayload::AnswerSdp(answer_sdp) => {
                if self.role != SessionRole::WhepPlay || !self.negotiated.remote_ufrag.is_empty() {
                    return Err(WebRtcSignalingError::BadRequest(
                        "session does not expect an SDP answer".into(),
                    ));
                }
                if let Some(ref tag) = normalized_if_match
                    && tag != "*"
                    && tag != self.transport.ice().local_ufrag()
                {
                    return Err(WebRtcSignalingError::PreconditionFailed(
                        "ETag mismatch".into(),
                    ));
                }

                // Validate the answer and prepare the final DTLS role before publishing
                // any remote state. An invalid answer leaves this offer retryable.
                let mut accepted = self.negotiated.clone();
                apply_whep_answer(&mut accepted, &answer_sdp)
                    .map_err(|e| WebRtcSignalingError::BadRequest(e.to_string()))?;
                let replacement =
                    if accepted.dtls_setup == SetupRole::Active && self.is_dtls_server() {
                        Some(
                            DtlsSession::new_client(self.cert_for_reinit.clone(), now)
                                .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))?,
                        )
                    } else {
                        None
                    };
                self.transport
                    .set_answer(accepted.remote_fingerprint.clone(), replacement)
                    .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))?;
                self.negotiated = accepted;
                tracks::register_local_tracks(&mut self.mux_engine, &self.negotiated);
                self.egress.retain_accepted(&self.negotiated, &self.obs);
                self.obs
                    .on_signaling_updated(self.transport.ice().local_ufrag(), &self.negotiated);
                self.apply_remote_ice(now)?;
                Ok(WebRtcPatchSessionResponse::NoContent)
            }
        }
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
        .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))
    }
}
