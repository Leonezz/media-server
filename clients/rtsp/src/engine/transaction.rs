//! Dialog commands and background keepalives share a CSeq space, but only a
//! matching final response may take ownership of a pending request.
use std::time::Instant;

use client_utils::{
    auth::{ClientAuth, WwwAuthenticateChallenge},
    errors::AuthChallengeError,
    tap::{TapDir, TapEvent, TapSignalingEvent, WireTap},
};
use rtsp_formats::{
    RtspMessage,
    consts::{methods::RtspMethod, status::RtspStatus, version::RtspVersion},
    header::{ContentType, RtspHeader},
    request::RtspRequest,
    response::RtspResponse,
};
use tokio_util::{bytes::Bytes, codec::Encoder};
use url::Url;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{RtspClientEngine, RtspClientEvent};
use crate::errors::{KeepaliveRejection, RtspClientError, RtspClientResult};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Dialog,
    Keepalive,
}

struct Request {
    method: RtspMethod,
    uri: Url,
    extra_headers: Vec<(RtspHeader, String)>,
    body: Option<(ContentType, Bytes)>,
    auth_retried: bool,
}

struct Pending {
    cseq: u32,
    request: Request,
}

pub(super) struct Transactions {
    last_cseq: u32,
    dialog: Option<Pending>,
    keepalive: Option<Pending>,
    auth: Option<ClientAuth>,
    cached_challenge: Option<WwwAuthenticateChallenge>,
    digest_nc: u32,
    unmatched: yams_diagnostics::FailureCount,
}

impl Transactions {
    pub(super) fn new(auth: Option<ClientAuth>) -> Self {
        Self {
            last_cseq: 0,
            dialog: None,
            keepalive: None,
            auth,
            cached_challenge: None,
            digest_nc: 0,
            unmatched: Default::default(),
        }
    }

    pub(super) fn cancel(&mut self) {
        self.keepalive = None;
        self.dialog = None;
    }

    fn slot(&mut self, slot: Slot) -> &mut Option<Pending> {
        match slot {
            Slot::Dialog => &mut self.dialog,
            Slot::Keepalive => &mut self.keepalive,
        }
    }

    fn take_final(&mut self, response: &RtspResponse) -> Option<(Slot, Pending)> {
        if response.status() == RtspStatus::Continue {
            return None;
        }
        let mut values = response
            .headers()
            .entries()
            .iter()
            .filter(|(header, _)| *header == RtspHeader::CSeq);
        let cseq = values.next()?.1.parse::<u32>().ok()?;
        if values.next().is_some() {
            return None;
        }
        for slot in [Slot::Dialog, Slot::Keepalive] {
            if let Some(pending) = self.slot(slot).take_if(|p| p.cseq == cseq) {
                return Some((slot, pending));
            }
        }
        None
    }

    fn next_cseq(&mut self) -> RtspClientResult<u32> {
        self.last_cseq = self
            .last_cseq
            .checked_add(1)
            .ok_or_else(|| RtspClientError::Protocol("RTSP CSeq exhausted".into()))?;
        Ok(self.last_cseq)
    }

    fn challenge(&mut self, response: &RtspResponse) -> Result<bool, AuthChallengeError> {
        if self
            .auth
            .as_ref()
            .and_then(ClientAuth::credentials)
            .is_none()
        {
            return Ok(false);
        }
        let headers = response.headers().get(RtspHeader::WWWAuthenticate);
        let Some(challenge) =
            WwwAuthenticateChallenge::select(headers.into_iter().map(String::as_str))?
        else {
            return Ok(false);
        };
        self.digest_nc = 0;
        self.cached_challenge = Some(challenge);
        Ok(true)
    }

    pub(super) fn build_authorization_header(
        &mut self,
        target_uri: &Url,
        method: RtspMethod,
        uri: &Url,
    ) -> Option<String> {
        if !crate::url::is_same_rtsp_origin(target_uri, uri) {
            return None;
        }
        let auth = self.auth.as_ref()?;
        if let Some(ref challenge) = self.cached_challenge
            && let Some((username, password)) = auth.credentials()
        {
            self.digest_nc = self.digest_nc.saturating_add(1);
            let method_str: &'static str = (&method).into();
            return Some(challenge.respond(
                method_str,
                uri.as_str(),
                username,
                password,
                self.digest_nc,
                None,
            ));
        }
        auth.preemptive_header()
    }
}

impl RtspClientEngine {
    pub(super) fn issue_request<T: WireTap>(
        &mut self,
        now: Instant,
        method: RtspMethod,
        uri: Url,
        extra_headers: Vec<(RtspHeader, String)>,
        body: Option<(ContentType, Bytes)>,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        self.queue(
            now,
            Slot::Dialog,
            Request {
                method,
                uri,
                extra_headers,
                body,
                auth_retried: false,
            },
            tap,
        )
    }

    pub(super) fn send_keepalive<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        // Only called when the next keepalive interval is due. Retire a lost
        // response so a busy media connection cannot suppress future requests.
        self.transactions.keepalive = None;
        let method = if self.server_methods.is_empty()
            || self.server_methods.contains(&RtspMethod::GetParameter)
        {
            RtspMethod::GetParameter
        } else {
            RtspMethod::Options
        };

        self.queue(
            now,
            Slot::Keepalive,
            Request {
                method,
                uri: self.aggregate_url(),
                extra_headers: Vec::new(),
                body: None,
                auth_retried: false,
            },
            tap,
        )
    }

    pub(super) fn accept_response<T: WireTap>(
        &mut self,
        now: Instant,
        response: &RtspResponse,
        tap: &mut T,
    ) -> RtspClientResult<Option<(RtspMethod, Url)>> {
        let Some((slot, Pending { cseq, mut request })) = self.transactions.take_final(response)
        else {
            if response.status() != RtspStatus::Continue
                && let Some(count) = self.transactions.unmatched.record()
            {
                tracing::debug!(operation = "rtsp.response", code = "rtsp.unmatched_response",
                    cseq = ?response.headers().cseq(), status = u16::from(response.status()), count,
                    "Ignoring unmatched RTSP response");
            }
            return Ok(None);
        };
        let mut challenge = None;
        if response.status() == RtspStatus::Unauthorized {
            if request.auth_retried {
                return Err(RtspClientError::AuthenticationFailed {
                    method: (&request.method).into(),
                    detail: "credentials rejected by server after challenge-response retry".into(),
                });
            }
            let retry = match self.transactions.challenge(response) {
                // The driver samples keepalive rejections while media keeps flowing.
                Err(error) if slot == Slot::Keepalive => {
                    challenge = Some(error);
                    false
                }
                result => result.ctx(RtspClientError::AuthChallenge, |error| {
                    let method: &'static str = (&request.method).into();
                    frame!(
                        "rtsp.challenge",
                        method,
                        cseq,
                        status = u16::from(response.status())
                    )
                    .with_reason(error.diagnostic())
                })?,
            };
            if retry {
                request.auth_retried = true;
                self.queue(now, slot, request, tap)?;
                return Ok(None);
            }
            if slot == Slot::Dialog {
                return Err(RtspClientError::AuthenticationFailed {
                    method: (&request.method).into(),
                    detail: "server returned 401 Unauthorized and no usable credentials/challenge were available".into(),
                });
            }
        }
        if slot == Slot::Keepalive {
            if !(200..300).contains(&u16::from(response.status())) {
                self.events
                    .push_back(RtspClientEvent::KeepaliveRejected(KeepaliveRejection {
                        method: (&request.method).into(),
                        cseq,
                        status: response.status(),
                        challenge,
                    }));
            }
            return Ok(None);
        }
        Ok(Some((request.method, request.uri)))
    }

    fn queue<T: WireTap>(
        &mut self,
        now: Instant,
        slot: Slot,
        request: Request,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.transactions.slot(slot).is_some() {
            return Err(RtspClientError::Protocol(
                "RTSP request already pending".into(),
            ));
        }
        let cseq = self.transactions.next_cseq()?;
        let method = request.method;
        let uri = &request.uri;
        let mut builder = RtspRequest::builder(method, uri.clone())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, cseq.to_string())?
            .header(RtspHeader::UserAgent, self.config.user_agent.clone())?;

        if let Some(ref sid) = self.session_id
            && !matches!(method, RtspMethod::Describe | RtspMethod::Announce)
        {
            builder = builder.header(RtspHeader::Session, sid.clone())?;
        }

        if let Some(auth_hdr) =
            self.transactions
                .build_authorization_header(&self.target.request_uri, method, uri)
        {
            builder = builder.header(RtspHeader::Authorization, auth_hdr)?;
        }

        builder = builder.headers(request.extra_headers.iter().cloned())?;
        if let Some((kind, body)) = &request.body {
            builder = builder.body(kind.clone(), body.clone());
        }

        self.write_control(now, RtspMessage::Request(builder.build()?), tap, || {
            format!("{method} (CSeq={cseq})")
        })?;
        *self.transactions.slot(slot) = Some(Pending { cseq, request });
        Ok(())
    }

    pub(super) fn reply_server_request<T: WireTap>(
        &mut self,
        now: Instant,
        request: &RtspRequest,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let status = match request.method() {
            RtspMethod::Options | RtspMethod::GetParameter | RtspMethod::PlayNotify => {
                RtspStatus::OK
            }
            _ => RtspStatus::MethodNotAllowed,
        };
        let mut builder = RtspResponse::builder(status).version(request.version().clone());
        if let Some(cseq) = request.headers().cseq() {
            builder = builder.header(RtspHeader::CSeq, cseq.to_string())?;
        }
        if let Some(ref sid) = self.session_id {
            builder = builder.header(RtspHeader::Session, sid.clone())?;
        }
        self.write_control(now, RtspMessage::Response(builder.build()?), tap, || {
            format!("{status} (reply to {})", request.method())
        })
    }

    fn write_control<T: WireTap>(
        &mut self,
        now: Instant,
        message: RtspMessage,
        tap: &mut T,
        summary: impl FnOnce() -> String,
    ) -> RtspClientResult<()> {
        let start = self.out_buf.len();
        self.codec.encode(message, &mut self.out_buf)?;
        if let Err(error) = self.check_output_budget(0, true) {
            self.out_buf.truncate(start);
            return Err(error);
        }
        if start == 0 && !self.out_buf.is_empty() {
            self.pending_write_since = Some(now);
        }
        if T::ENABLED {
            let raw_bytes = super::dialog::redact_sdes_crypto_bytes(Bytes::copy_from_slice(
                &self.out_buf[start..],
            ));
            tap.on_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::RtspControl {
                    direction: TapDir::Tx,
                    summary: summary(),
                    raw_bytes,
                }),
            );
        }
        Ok(())
    }
}
