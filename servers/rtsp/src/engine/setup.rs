//! SDP and SETUP negotiation. Routing tables only change after a track and
//! response have both been constructed successfully.
use std::{collections::HashMap, sync::Arc, time::Instant};

use rtp_adapter::{
    errors::RtpAdapterError,
    sdp::{RtpMediaParameters, RtpTrackSpec},
};
use rtp_formats::codec::vvc::VvcSendMode;
use rtp_session::srtp::SrtpProfile;
use rtsp_formats::{
    consts::status::RtspStatus,
    header::{
        RtspHeader,
        transport::{TransportCast, TransportHeader, TransportMode, TransportPorts},
    },
    request::RtspRequest,
    response::RtspResponse,
    sdp_extension::{control::RtspSDPControl, presentation_sdp},
};
use sdp_formats::{
    attributes::{SDPAttribute, crypto::SdpCryptoAttribute, rtcp::RtcpMux, rtpmap::RtpMap},
    builder::SdpMediaBuilder,
    session::{SDPAttrManager, SDPMediaDescription, SDPMediaType, Sdp},
};
use stream_center::events::StreamDescription;
use url::{Position, Url};
use utils::random::random_fill;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{Presentation, RtspDirection, RtspEngineMode, RtspServerEngine, RtspTrackState};
use crate::{
    errors::{RtspServerError, RtspServerResult},
    obs::RtspTrackObs,
};

/// Multicast group allocation parameters applied to a staged `SETUP` response.
pub struct MulticastSetupParams {
    pub group_ip: std::net::Ipv4Addr,
    pub ports: (u16, u16),
    pub ssrc: u32,
    pub ttl: u8,
}

/// A validated request borrows the engine until the transaction ends.
/// Its channel allocation can never be applied to another presentation.
pub struct RtspSetupPlan<'a> {
    engine: &'a mut RtspServerEngine,
    pub(super) is_record: bool,
    pub(super) is_tcp: bool,
    pub(super) client_ports: Option<(u16, u16)>,
    pub(super) requested_interleaved: Option<(u8, u8)>,
    pub(super) control_uri: String,
    pub(super) media_sdp: SDPMediaDescription,
    pub(super) rtpmap: RtpMap,
    pub(super) fmtp: Option<sdp_formats::attributes::fmtp::FormatParameters>,
    pub(super) transport: TransportHeader,
    pub(super) srtp: Option<(SrtpProfile, Vec<u8>)>,
}

#[must_use = "dropping a staged track rolls back SETUP"]
pub struct StagedSetup<'a> {
    engine: &'a mut RtspServerEngine,
    track: RtspTrackState,
    session_id: String,
    server_transport: TransportHeader,
    response: RtspResponse,
}

pub struct RtspSetupCommit {
    pub track_index: usize,
    pub server_transport: TransportHeader,
    pub track_obs: Arc<RtspTrackObs>,
    pub response: RtspResponse,
}

#[derive(Default)]
pub(super) struct InterleavedChannels {
    routes: HashMap<u8, (usize, bool)>,
    next: u8,
}

impl InterleavedChannels {
    pub(super) fn lookup(&self, channel: u8) -> Option<(usize, bool)> {
        self.routes.get(&channel).copied()
    }

    fn available(&self, (rtp, rtcp): (u8, u8)) -> bool {
        !self.routes.contains_key(&rtp) && !self.routes.contains_key(&rtcp)
    }

    fn select(&self, requested: Option<(u8, u8)>) -> RtspServerResult<(u8, u8)> {
        if let Some(pair) = requested.filter(|&pair| self.available(pair)) {
            return Ok(pair);
        }
        // Search the finite channel space once, wrapping to reuse gaps left by
        // explicit assignments. An implicit pair always needs two channels.
        (self.next..u8::MAX)
            .chain(0..self.next)
            .map(|ch| (ch, ch + 1))
            .find(|&pair| self.available(pair))
            .ok_or_else(|| {
                RtspServerError::InvalidTransport("no available interleaved channel pair".into())
            })
    }

    fn register(&mut self, (rtp, rtcp): (u8, u8), track: usize) {
        self.routes.insert(rtp, (track, false));
        if rtp != rtcp {
            self.routes.insert(rtcp, (track, true));
        }
        if rtp.max(rtcp) >= self.next {
            self.next = rtp.max(rtcp).wrapping_add(1);
        }
    }
}

impl RtspServerEngine {
    /// Validate a `SETUP` request against the current session SDP and transport profile.
    pub fn prepare_setup(&mut self, request: &RtspRequest) -> RtspServerResult<RtspSetupPlan<'_>> {
        let Some(transport) = request.headers().transport() else {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        };
        let Some(profile) = transport.profile else {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        };
        if !profile.is_tcp() && !profile.is_udp() {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }
        // Never allow plaintext UDP media over RTSPS, and never allow SDES keys over cleartext RTSP.
        if (self.tls_control && profile.is_udp() && !profile.is_savp())
            || (!self.tls_control && profile.is_savp())
        {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }

        let is_record = match transport.mode.first() {
            None | Some(TransportMode::Play) => false,
            Some(TransportMode::Record) => true,
            Some(TransportMode::Other(_)) => {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            }
        };

        let Some(presentation) = &self.presentation else {
            return Err(RtspServerError::SetupRejected(RtspStatus::NotAcceptable));
        };
        if is_record != (presentation.direction == RtspDirection::Record)
            || matches!(
                self.mode,
                RtspEngineMode::Playing | RtspEngineMode::Recording
            )
        {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::MethodNotValidInThisState,
            ));
        }

        let is_tcp = profile.is_tcp();
        let is_multicast = matches!(transport.cast, Some(TransportCast::Multicast));
        if is_multicast && (is_tcp || is_record || self.tls_control || profile.is_savp()) {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }
        let client_ports = if !is_tcp && !is_multicast {
            let Some(ports) = transport
                .client_port
                .and_then(|ports| transport.unicast_ports(ports, request.version()).ok())
            else {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            if ports.0 == 0 || ports.1 == 0 || (!transport.rtcp_mux && ports.0 == ports.1) {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            }
            // Explicit RTSP 1.0 extension using RFC 7826 C.1.6.4 semantics.
            // Accepting the offer selects the first address only. Never bind,
            // advertise or contact a spare control port in this mode.
            Some(if transport.rtcp_mux {
                (ports.0, ports.0)
            } else {
                ports
            })
        } else {
            None
        };

        let mut matched = None;
        for (media_index, media) in presentation.sdp.media_description.iter().enumerate() {
            let Some(control) = extract_media_control(media) else {
                continue;
            };
            if !request
                .uri()
                .is_ok_and(|url| presentation.control_matches(&control, url))
            {
                continue;
            }
            let selected = RtpTrackSpec::select(media);
            let variant = match selected {
                Err(RtpAdapterError::Sdp(_)) => RtspServerError::ConflictingPayloads,
                _ => RtspServerError::SelectTrack,
            };
            let rtpmap = selected
                .ctx(variant, |error| {
                    frame!("rtsp.setup_track", media_index, is_record)
                        .with_reason(error.diagnostic())
                })?
                .ok_or(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedMediaType,
                ))?;
            matched = Some((control.url_to_str().to_owned(), media.clone(), rtpmap));
            break;
        }

        let Some((control_uri, media_sdp, rtpmap)) = matched else {
            return Err(RtspServerError::SetupRejected(RtspStatus::NotFound));
        };

        if !matches!(
            media_sdp.media_line.media_type,
            SDPMediaType::Audio | SDPMediaType::Video
        ) {
            return Err(RtspServerError::SetupRejected(RtspStatus::BadRequest));
        }

        if transport.rtcp_mux
            && (is_tcp
                || is_multicast
                || is_record
                || !RtcpMux::offered_by(&media_sdp)
                || !transport.src_addr.is_empty()
                || !transport.dest_addr.is_empty())
        {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }

        if self.tracks.iter().any(|t| t.control_uri() == control_uri) {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::MethodNotValidInThisState,
            ));
        }

        // Forbid mixing unicast and multicast SETUP within one RTSP session.
        if self
            .tracks
            .iter()
            .any(|t| t.shared_multicast != is_multicast)
        {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::MethodNotValidInThisState,
            ));
        }
        let media_is_savp = is_record && media_sdp.media_line.protocol.is_savp();
        if media_is_savp && !profile.is_savp() {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }
        let srtp = if profile.is_savp() || media_is_savp {
            let Some(selected) = select_supported_sdes_crypto(&media_sdp)? else {
                return Err(RtspServerError::SetupRejected(
                    RtspStatus::UnsupportedTransport,
                ));
            };
            Some(selected)
        } else {
            None
        };

        Ok(RtspSetupPlan {
            engine: self,
            is_record,
            is_tcp,
            client_ports,
            requested_interleaved: transport.interleaved,
            control_uri,
            media_sdp,
            rtpmap: rtpmap.map,
            fmtp: rtpmap.fmtp,
            transport,
            srtp,
        })
    }
}

impl<'a> RtspSetupPlan<'a> {
    pub(super) fn local_cname(&self) -> &str {
        &self.engine.cname
    }

    pub fn client_ports(&self) -> Option<(u16, u16)> {
        self.client_ports
    }

    pub fn is_multicast(&self) -> bool {
        matches!(self.transport.cast, Some(TransportCast::Multicast))
    }

    pub fn control_uri(&self) -> &str {
        &self.control_uri
    }

    /// Build the single multicast track spec corresponding to this `SETUP` request.
    pub(crate) fn multicast_track_spec(&self) -> crate::multicast::MulticastTrackSpec {
        crate::multicast::MulticastTrackSpec {
            control_uri: self.control_uri.clone(),
            media_type: self.media_sdp.media_line.media_type.clone(),
            rtpmap: self.rtpmap.clone(),
            fmtp: self.fmtp.clone(),
        }
    }

    /// Stage a multicast `SETUP` response backed by the shared [`crate::multicast::MulticastBroadcaster`].
    pub fn stage_multicast(
        self,
        now: Instant,
        new_session_id: String,
        target: MulticastSetupParams,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<StagedSetup<'a>> {
        let mut server_transport = self.transport.clone();
        server_transport.cast = Some(TransportCast::Multicast);
        server_transport.destination = Some(target.group_ip.to_string());
        server_transport.port = Some(target.ports);
        server_transport.ttl = Some(target.ttl);
        server_transport.ssrc_list = vec![target.ssrc];
        server_transport.server_port = None;
        server_transport.client_port = None;
        server_transport.interleaved = None;

        let track = RtspTrackState::new_multicast(
            &self,
            &server_transport,
            self.engine.anchor.reanchor_at(now),
            target.ssrc,
            initial_rtcp_jitter,
        )?;
        let sid = self.engine.session_id.as_deref().unwrap_or(&new_session_id);
        let timeout_secs = super::SESSION_TIMEOUT.as_secs();
        let response = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Transport, format!("{}", server_transport))?
            .header(RtspHeader::Session, format!("{};timeout={}", sid, timeout_secs))?
            .header(RtspHeader::AcceptRanges, "npt")?
            .header(
                RtspHeader::MediaProperties,
                "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0",
            )?
            .build()?;

        Ok(StagedSetup {
            engine: self.engine,
            track,
            session_id: new_session_id,
            server_transport,
            response,
        })
    }

    /// Construct the codec, packet routing and response without installing
    /// any of them. The driver can still fail to acquire its publication.
    pub fn stage(
        self,
        now: Instant,
        local_ssrc: u32,
        new_session_id: String,
        udp_server_ports: Option<(u16, u16)>,
        initial_rtcp_jitter: f64,
    ) -> RtspServerResult<StagedSetup<'a>> {
        let mut server_transport = self.transport.clone();
        server_transport.cast.get_or_insert(TransportCast::Unicast);
        if !self.is_record {
            // Identify the primary even if the initial SR beats the RTP
            // datagram to its receiver on a separate UDP socket.
            server_transport.ssrc_list = vec![local_ssrc];
        }

        if self.is_tcp {
            let (rtp_ch, rtcp_ch) = self
                .engine
                .interleaved_channels
                .select(self.requested_interleaved)?;
            server_transport.interleaved = Some((rtp_ch, rtcp_ch));
            server_transport.server_port = None;
        } else {
            let Some(ports) = udp_server_ports else {
                return Err(RtspServerError::InvalidTransport(
                    "UDP SETUP commit requires bound server_port pair".to_owned(),
                ));
            };
            if server_transport.rtcp_mux != (ports.0 == ports.1) {
                return Err(RtspServerError::InvalidTransport(
                    "UDP sockets do not match the RTCP-mux agreement".to_owned(),
                ));
            }
            server_transport.client_port = self.client_ports.map(TransportPorts::selected);
            server_transport.server_port = Some(TransportPorts::selected(ports));
            server_transport.interleaved = None;
        }

        let track = RtspTrackState::new(
            &self,
            &server_transport,
            self.engine.anchor.reanchor_at(now),
            local_ssrc,
            initial_rtcp_jitter,
        )?;
        let sid = self.engine.session_id.as_deref().unwrap_or(&new_session_id);
        let timeout_secs = super::SESSION_TIMEOUT.as_secs();
        let response = RtspResponse::builder(RtspStatus::OK)
            .header(RtspHeader::Transport, format!("{}", server_transport))?
            .header(RtspHeader::Session, format!("{};timeout={}", sid, timeout_secs))?
            .header(RtspHeader::AcceptRanges, "npt")?
            .header(
                RtspHeader::MediaProperties,
                "Random Access: No-Seeking, Content Modifications: TimeProgressing, Retention: Time-Duration=0.0",
            )?
            .build()?;

        Ok(StagedSetup {
            engine: self.engine,
            track,
            session_id: new_session_id,
            server_transport,
            response,
        })
    }
}

impl StagedSetup<'_> {
    /// All fallible work precedes this synchronous transfer of ownership.
    pub fn commit(self) -> RtspSetupCommit {
        let Self {
            engine,
            track,
            session_id,
            server_transport,
            response,
        } = self;
        let track_index = engine.tracks.len();
        if let Some(pair) = server_transport.interleaved {
            engine.interleaved_channels.register(pair, track_index);
        }
        engine.mode = if let Some(ingest) = track.record_ingest() {
            engine.interleave.add_track(ingest);
            engine.record_sync.setup(track_index, &track);
            RtspEngineMode::PublishSetup
        } else {
            RtspEngineMode::PlaySetup
        };
        let track_obs = Arc::clone(track.observer());
        engine.tracks.push(track);
        engine.session_id.get_or_insert(session_id);
        RtspSetupCommit {
            track_index,
            server_transport,
            track_obs,
            response,
        }
    }
}

/// Build the RFC 8866 / RFC 2326 `DESCRIBE` SDP from effective track configurations.
pub fn build_describe_sdp(media_description: &StreamDescription) -> RtspServerResult<Sdp> {
    build_describe_sdp_with_options(media_description, false)
}

/// Build `DESCRIBE` SDP, optionally attaching fresh RFC 4568 SDES `a=crypto:` offers for RTSPS.
///
/// Media lines intentionally remain `RTP/AVP` even when SDES offers are attached so RTSP 1.0
/// clients (such as FFmpeg) using `RTP/AVP/TCP` inside TLS continue to interoperate;
/// [`RtspServerEngine::prepare_setup`] still rejects plain UDP `RTP/AVP` over RTSPS with `461`.
pub fn build_describe_sdp_with_options(
    media_description: &StreamDescription,
    include_sdes_crypto: bool,
) -> RtspServerResult<Sdp> {
    build_describe_sdp_with_vvc_mode(
        media_description,
        include_sdes_crypto,
        VvcSendMode::IN_ORDER,
    )
}

/// Describe the local PLAY policy independently of the source's ANNOUNCE.
pub fn build_describe_sdp_with_vvc_mode(
    media_description: &StreamDescription,
    include_sdes_crypto: bool,
    vvc_send_mode: VvcSendMode,
) -> RtspServerResult<Sdp> {
    let mut sdp_builder = presentation_sdp(media_description.stream_id.to_string());

    if media_description.has_audio
        && let Some(ref audio_config) = media_description.audio_config
    {
        let mut audio = RtpMediaParameters::from_audio_config(audio_config)
            .ctx(RtspServerError::BuildDescription, |e| {
                frame!("rtsp.describe_track", media = "audio").with_reason(e.diagnostic())
            })?
            .into_rtp_avp_media_with_dtmf()
            .attribute_extension(RtcpMux)
            .attribute_extension(RtspSDPControl::Relative("control=audio".to_owned()));
        if include_sdes_crypto {
            audio = attach_sdes_crypto_offers(audio);
        }
        sdp_builder = sdp_builder.media_description(audio);
    }

    if media_description.has_video
        && let Some(ref video_config) = media_description.video_config
    {
        let mut video =
            RtpMediaParameters::from_video_config_with_vvc_mode(video_config, vvc_send_mode)
                .ctx(RtspServerError::BuildDescription, |e| {
                    frame!("rtsp.describe_track", media = "video").with_reason(e.diagnostic())
                })?
                .into_rtp_avp_media()
                .attribute_extension(RtcpMux)
                .attribute_extension(RtspSDPControl::Relative("control=video".to_owned()));
        if include_sdes_crypto {
            video = attach_sdes_crypto_offers(video);
        }
        sdp_builder = sdp_builder.media_description(video);
    }

    sdp_builder
        .build()
        .ctx(RtspServerError::BuildDescription, |e| {
            frame!(
                "rtsp.build_describe",
                audio = media_description.has_audio,
                video = media_description.has_video
            )
            .with_reason(e.diagnostic())
        })
}

pub(super) fn attach_sdes_crypto_offers(builder: SdpMediaBuilder) -> SdpMediaBuilder {
    let mut gcm_key = vec![0u8; SrtpProfile::AeadAes128Gcm.master_key_salt_len()];
    random_fill(&mut gcm_key);
    builder.attribute(SDPAttribute::Crypto(SdpCryptoAttribute::new(
        1,
        SrtpProfile::AeadAes128Gcm.sdes_suite_name(),
        gcm_key,
    )))
}

fn select_supported_sdes_crypto(
    media: &SDPMediaDescription,
) -> RtspServerResult<Option<(SrtpProfile, Vec<u8>)>> {
    let mut seen_tags = std::collections::HashSet::new();
    let mut selected = None;
    for attr in &media.attributes {
        let SDPAttribute::Crypto(crypto) = attr else {
            continue;
        };
        // RFC 4568 §9.1 requires unique crypto tag values within a media description.
        if !seen_tags.insert(crypto.tag) {
            return Err(RtspServerError::SetupRejected(
                RtspStatus::UnsupportedTransport,
            ));
        }
        if selected.is_none()
            && let Some(profile) = SrtpProfile::from_sdes_suite(&crypto.suite)
            && crypto.key_salt.len() == profile.master_key_salt_len()
        {
            selected = Some((profile, crypto.key_salt.clone()));
        }
    }
    Ok(selected)
}

fn extract_media_control(media: &SDPMediaDescription) -> Option<RtspSDPControl> {
    if let Some(ctrl) = media.get_extension_attr::<RtspSDPControl>() {
        return Some(ctrl);
    }
    media.attributes.iter().find_map(|attr| {
        if let SDPAttribute::Trivial(trivial) = attr
            && trivial.name == "control"
        {
            RtspSDPControl::try_from(trivial).ok()
        } else {
            None
        }
    })
}

impl Presentation {
    fn control_matches(&self, control: &RtspSDPControl, uri: &Url) -> bool {
        if !self.same_authority(uri) {
            return false;
        }
        let aggregate = self.aggregate.path().trim_end_matches('/');
        let Some(suffix) = uri.path().strip_prefix(aggregate) else {
            return false;
        };
        if !suffix.is_empty() && !suffix.starts_with('/') {
            return false;
        }
        match control {
            RtspSDPControl::Absolute(expected) => {
                self.same_authority(expected)
                    && expected[Position::BeforePath..] == uri[Position::BeforePath..]
            }
            RtspSDPControl::Relative(relative) => {
                let (path, query) = relative
                    .split_once('?')
                    .map_or((relative.as_str(), None), |(path, query)| {
                        (path, Some(query))
                    });
                let path_matches = if path.starts_with('/') {
                    uri.path() == path
                } else if path.is_empty() {
                    suffix.is_empty()
                } else {
                    suffix.strip_prefix('/') == Some(path)
                };
                path_matches && uri.query() == query
            }
            RtspSDPControl::Asterisk => suffix.is_empty() && uri.query().is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_selection_wraps_and_reports_exhaustion_without_replacing_tracks() {
        let mut channels = InterleavedChannels::default();
        channels.register((254, 255), 127);
        assert_eq!(channels.select(Some((254, 255))).unwrap(), (0, 1));
        for track in 0..127 {
            let pair = channels.select(None).unwrap();
            assert_eq!(pair, (track * 2, track * 2 + 1));
            channels.register(pair, track.into());
        }
        assert!(matches!(
            channels.select(None),
            Err(RtspServerError::InvalidTransport(_))
        ));
        assert_eq!(channels.lookup(255), Some((127, true)));
        assert_eq!(channels.lookup(0), Some((0, false)));
    }

    #[test]
    fn duplicate_sdes_crypto_tag_is_rejected() {
        let crypto1 = SdpCryptoAttribute::new(1, "AEAD_AES_128_GCM", vec![1u8; 28]);
        let crypto2 = SdpCryptoAttribute::new(1, "AES_CM_128_HMAC_SHA1_80", vec![2u8; 30]);
        let sdp: Sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=dup\r\nt=0 0\r\n\
             m=video 0 RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n\
             a=control:streamid=0\r\na=crypto:{crypto1}\r\na=crypto:{crypto2}\r\n"
        )
        .parse()
        .unwrap();
        let err = select_supported_sdes_crypto(&sdp.media_description[0]).unwrap_err();
        assert!(matches!(
            err,
            RtspServerError::SetupRejected(RtspStatus::UnsupportedTransport)
        ));
    }
}
