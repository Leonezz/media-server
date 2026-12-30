use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use super::{
    DialogRole, RtspClientEngine, RtspClientEvent, RtspClientPhase, RtspSrtpPolicy,
    RtspTransportPreference,
};
use crate::{
    errors::{RtspClientError, RtspClientResult},
    sdp::parse_describe_presentation,
};
use client_utils::{
    rtp::new_rtp_negotiation,
    tap::{TapDir, TapEvent, TapSignalingEvent, WireTap},
};
use iana_formats::media_types::MIME_APPLICATION_SDP;
use rtsp_formats::{
    consts::{methods::RtspMethod, status::RtspStatus},
    header::{
        RtspHeader,
        transport::{
            TransportCast, TransportHeader, TransportMode, TransportPorts, TransportProtocol,
        },
    },
    response::RtspResponse,
};
use url::Url;

const MIN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);

pub(super) fn redact_sdes_crypto_sdp(sdp: &str) -> std::borrow::Cow<'_, str> {
    if !sdp
        .as_bytes()
        .windows(9)
        .any(|w| w.eq_ignore_ascii_case(b"a=crypto:"))
    {
        return std::borrow::Cow::Borrowed(sdp);
    }
    let mut out = String::with_capacity(sdp.len());
    for segment in sdp.split_inclusive('\n') {
        let trimmed = segment.trim_start();
        if trimmed.len() >= 9 && trimmed[..9].eq_ignore_ascii_case("a=crypto:") {
            let mut rest = segment;
            while let Some(pos) = rest
                .as_bytes()
                .windows(7)
                .position(|w| w.eq_ignore_ascii_case(b"inline:"))
            {
                let prefix_end = pos + 7;
                out.push_str(&rest[..prefix_end]);
                out.push_str("<redacted>");
                let after = &rest[prefix_end..];
                let skip = after
                    .find(|c: char| c.is_ascii_whitespace() || c == ';' || c == '|')
                    .unwrap_or(after.len());
                rest = &after[skip..];
            }
            out.push_str(rest);
        } else {
            out.push_str(segment);
        }
    }
    std::borrow::Cow::Owned(out)
}

pub(super) fn redact_sdes_crypto_bytes(raw: tokio_util::bytes::Bytes) -> tokio_util::bytes::Bytes {
    if !raw.windows(9).any(|w| w.eq_ignore_ascii_case(b"a=crypto:")) {
        return raw;
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return raw;
    };
    match redact_sdes_crypto_sdp(text) {
        std::borrow::Cow::Borrowed(_) => raw,
        std::borrow::Cow::Owned(redacted) => tokio_util::bytes::Bytes::from(redacted),
    }
}

impl RtspClientEngine {
    pub(super) fn start_dialog<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        self.tap_seq.bind(tap);
        if self.config.send_options {
            self.phase = RtspClientPhase::WaitingOptions;
            let uri = self.target.request_uri.clone();
            return self.issue_request(now, RtspMethod::Options, uri, Vec::new(), None, tap);
        }
        self.advance_after_options(now, tap)
    }

    fn advance_after_options<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        match self.role {
            DialogRole::Play => {
                self.phase = RtspClientPhase::WaitingDescribe;
                let uri = self.target.request_uri.clone();
                self.issue_request(
                    now,
                    RtspMethod::Describe,
                    uri,
                    vec![(RtspHeader::Accept, MIME_APPLICATION_SDP.to_owned())],
                    None,
                    tap,
                )
            }
            DialogRole::Publish => {
                let sdp_text = self
                    .presentation
                    .as_ref()
                    .ok_or(RtspClientError::NoSupportedMediaTracks)?
                    .sdp_text
                    .clone();
                if T::ENABLED {
                    let redacted = redact_sdes_crypto_sdp(&sdp_text);
                    tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::Sdp {
                            kind: "announce",
                            direction: TapDir::Tx,
                            negotiation: None,
                            sdp_text: Arc::from(redacted.as_ref()),
                        }),
                    );
                }
                self.phase = RtspClientPhase::WaitingAnnounce;
                let uri = self.target.request_uri.clone();
                self.issue_request(
                    now,
                    RtspMethod::Announce,
                    uri,
                    Vec::new(),
                    Some((rtsp_formats::header::ContentType::Sdp, sdp_text.into())),
                    tap,
                )
            }
        }
    }

    pub(super) fn begin_track_setup<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let tracks_len = self
            .presentation
            .as_ref()
            .map(|p| p.tracks.len())
            .unwrap_or(0);
        if track_index >= tracks_len {
            return match self.role {
                DialogRole::Play => {
                    self.start_playout();
                    self.send_play(now, tap)
                }
                DialogRole::Publish => self.send_record(now, tap),
            };
        }

        let is_multicast = self.config.transport == RtspTransportPreference::UdpMulticast;
        if self.offer_udp && !is_multicast && !self.staged_udp_ports.contains_key(&track_index) {
            self.phase = RtspClientPhase::WaitingUdpPorts { track_index };
            self.events
                .push_back(RtspClientEvent::NeedUdpPorts { track_index });
            return Ok(());
        }

        let track = &self.presentation.as_ref().unwrap().tracks[track_index];
        let setup_url = track.setup_url.clone();
        let use_srtp = match self.config.srtp {
            RtspSrtpPolicy::Disabled => false,
            RtspSrtpPolicy::PreferOnTls => self.target.is_tls && track.crypto.is_some(),
            RtspSrtpPolicy::Required => {
                if !self.target.is_tls || track.crypto.is_none() {
                    return Err(RtspClientError::UnsupportedTransport {
                        method: "SETUP",
                        detail: "SRTP required but TLS or supported a=crypto: is missing"
                            .to_owned(),
                    });
                }
                true
            }
        };
        self.staged_srtp_requests.insert(track_index, use_srtp);

        let mut transport = TransportHeader {
            cast: Some(if is_multicast {
                TransportCast::Multicast
            } else {
                TransportCast::Unicast
            }),
            ..Default::default()
        };
        if is_multicast {
            transport.profile = Some(TransportProtocol::RtpAvpUdp);
            transport.mode.push(TransportMode::Play);
        } else if self.offer_udp {
            let offer = self.staged_udp_ports[&track_index];
            transport.profile = Some(if use_srtp {
                TransportProtocol::RtpSavpfUdp
            } else {
                TransportProtocol::RtpAvpUdp
            });
            // Offer both ports. A peer that ignores RTCP-mux can still
            // accept ordinary unicast without another SETUP transaction.
            transport.client_port = Some(TransportPorts::Pair(offer.rtp.port(), offer.rtcp.port()));
            transport.rtcp_mux = offer.rtcp_mux;
        } else {
            let rtp_ch = (track_index as u8).saturating_mul(2);
            let rtcp_ch = rtp_ch.saturating_add(1);
            transport.profile = Some(if use_srtp {
                TransportProtocol::RtpSavpfTcp
            } else {
                TransportProtocol::RtpAvpTcp
            });
            transport.interleaved = Some((rtp_ch, rtcp_ch));
        }
        if !is_multicast && self.role == DialogRole::Publish {
            transport.mode.push(TransportMode::Record);
        }

        self.phase = RtspClientPhase::WaitingSetup { track_index };
        self.issue_request(
            now,
            RtspMethod::Setup,
            setup_url,
            vec![(RtspHeader::Transport, transport.to_string())],
            None,
            tap,
        )
    }

    fn send_play<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        let uri = self.aggregate_url();
        self.phase = RtspClientPhase::WaitingPlay;
        self.issue_request(
            now,
            RtspMethod::Play,
            uri,
            vec![(RtspHeader::Range, "npt=0.000-".to_owned())],
            None,
            tap,
        )
    }

    fn send_record<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        let uri = self.aggregate_url();
        self.phase = RtspClientPhase::WaitingRecord;
        self.issue_request(
            now,
            RtspMethod::Record,
            uri,
            vec![(RtspHeader::Range, "npt=0.000-".to_owned())],
            None,
            tap,
        )
    }

    pub(super) fn handle_response<T: WireTap>(
        &mut self,
        now: Instant,
        response: RtspResponse,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let Some((method, uri)) = self.accept_response(now, &response, tap)? else {
            return Ok(());
        };

        // Automatic UDP -> TCP Interleaved fallback on `461 Unsupported Transport`.
        if response.status() == RtspStatus::UnsupportedTransport
            && let RtspClientPhase::WaitingSetup { track_index } = self.phase
        {
            if let Some(offer) = self.staged_udp_ports.get_mut(&track_index)
                && offer.rtcp_mux
            {
                // A 461 rejected the extension. Reuse the still-bound pair
                // exactly once before considering an explicit TCP fallback.
                offer.rtcp_mux = false;
                return self.begin_track_setup(now, track_index, tap);
            }
            if self.offer_udp
                && self.config.transport == RtspTransportPreference::UdpWithTcpFallback
            {
                self.staged_udp_ports.remove(&track_index);
                self.offer_udp = false;
                self.events
                    .push_back(RtspClientEvent::UdpFallbackToTcp { track_index });
                return self.begin_track_setup(now, track_index, tap);
            }
            let method_str: &'static str = (&method).into();
            return Err(RtspClientError::UnsupportedTransport {
                method: method_str,
                detail: format!("track {track_index} transport rejected by server"),
            });
        }

        // Some minimal RTSP servers return 405/501 on initial OPTIONS; gracefully proceed.
        if self.phase == RtspClientPhase::WaitingOptions
            && matches!(
                response.status(),
                RtspStatus::MethodNotAllowed | RtspStatus::NotImplemented
            )
        {
            return self.advance_after_options(now, tap);
        }

        if response.status() != RtspStatus::OK {
            let method_str: &'static str = (&method).into();
            return Err(RtspClientError::UnexpectedStatus {
                method: method_str,
                status: response.status(),
            });
        }

        self.capture_session_header(&response);

        match self.phase {
            RtspClientPhase::WaitingOptions => {
                if let Some(public_hdr) = response.headers().get_unique(RtspHeader::Public) {
                    self.server_methods = public_hdr
                        .split(',')
                        .filter_map(|m| m.trim().parse::<RtspMethod>().ok())
                        .collect();
                }
                self.advance_after_options(now, tap)
            }
            RtspClientPhase::WaitingDescribe => {
                let sdp_text = response.body_text()?.ok_or_else(|| {
                    RtspClientError::Protocol("DESCRIBE 200 OK missing SDP body".to_owned())
                })?;
                let negotiation = new_rtp_negotiation::<T>();
                if T::ENABLED {
                    let redacted = redact_sdes_crypto_sdp(sdp_text);
                    tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::Sdp {
                            kind: "describe",
                            direction: TapDir::Rx,
                            negotiation,
                            sdp_text: Arc::from(redacted.as_ref()),
                        }),
                    );
                }
                let base_url = extract_content_base(&response, &self.target.request_uri, &uri);
                let plan = parse_describe_presentation(sdp_text, &base_url)?;
                self.presentation = Some(plan);
                self.rtp_negotiation = negotiation;
                self.begin_track_setup(now, 0, tap)
            }
            RtspClientPhase::WaitingAnnounce => self.begin_track_setup(now, 0, tap),
            RtspClientPhase::WaitingSetup { track_index } => {
                self.commit_track_setup(now, track_index, &response, tap)?;
                if self.queue_initial_receiver_report(now, track_index, tap)? {
                    self.phase = RtspClientPhase::WaitingInitialRtcp { track_index };
                    return Ok(());
                }
                self.begin_track_setup(now, track_index + 1, tap)
            }
            RtspClientPhase::WaitingPlay => {
                self.phase = RtspClientPhase::Playing;
                self.play_started = Some(now);
                self.keepalive_deadline = now.checked_add(self.keepalive_interval());
                self.events.push_back(RtspClientEvent::PlayStarted {
                    session_established: self.session_established(),
                    tracks_count: self.tracks.len(),
                });
                Ok(())
            }
            RtspClientPhase::WaitingRecord => {
                self.phase = RtspClientPhase::Recording;
                self.keepalive_deadline = now.checked_add(self.keepalive_interval());
                self.events.push_back(RtspClientEvent::PublishStarted {
                    session_established: self.session_established(),
                    tracks_count: self.tracks.len(),
                });
                Ok(())
            }
            RtspClientPhase::WaitingTeardown => {
                self.phase = RtspClientPhase::Closed;
                self.keepalive_deadline = None;
                self.events.push_back(RtspClientEvent::TeardownCompleted);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn capture_session_header(&mut self, response: &RtspResponse) {
        let Some(raw) = response.headers().get_unique(RtspHeader::Session) else {
            return;
        };
        let mut parts = raw.split(';');
        let sid = parts.next().unwrap_or_default().trim();
        if !sid.is_empty() && self.session_id.is_none() {
            self.session_id = Some(sid.to_owned());
        }
        for param in parts {
            if let Some((k, v)) = param.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("timeout")
                && let Ok(secs) = v.trim().parse::<u64>()
                && secs > 0
            {
                self.session_timeout = Duration::from_secs(secs);
            }
        }
    }

    pub(super) fn keepalive_interval(&self) -> Duration {
        (self.session_timeout / 2).max(MIN_KEEPALIVE_INTERVAL)
    }

    pub(super) fn aggregate_url(&self) -> Url {
        self.presentation
            .as_ref()
            .map(|p| p.aggregate_url.clone())
            .unwrap_or_else(|| self.target.request_uri.clone())
    }
}

fn extract_content_base(response: &RtspResponse, target_uri: &Url, fallback: &Url) -> Url {
    if let Some(cb) = response.headers().get_unique(RtspHeader::ContentBase)
        && let Ok(parsed) = Url::parse(cb.trim())
        && crate::url::is_same_rtsp_origin(target_uri, &parsed)
    {
        return parsed;
    }
    if let Some(cl) = response.headers().get_unique(RtspHeader::ContentLocation)
        && let Ok(parsed) = Url::parse(cl.trim())
        && crate::url::is_same_rtsp_origin(target_uri, &parsed)
    {
        return parsed;
    }
    fallback.clone()
}
