//! Bidirectional WebRTC SDP Offer/Answer negotiation for both servers and clients:
//! - Server: WHIP Offer -> Answer, WHEP Client-Offer -> Answer, WHEP Server-Offer + Client-Answer
//! - Client: WHIP Client-Offer (single-layer & Simulcast) + Server-Answer,
//!   WHEP Client-Offer (multi-codec) + Server-Answer, and WHEP Server-Offer -> Client-Answer.

use std::{fmt, net::IpAddr};

use codec_common::video::VideoCodecCommon;
use rtp_formats::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};
use sdp_formats::{errors::SDPError, session::RtpPayloadSource};
use webrtc_formats::sdp_extension::{
    rfc8122::SetupRole,
    rfc8445::{Candidate, ScopedIceCredentials},
    rfc8830::{Msid, MsidSemantic},
    rfc8840::{IceRestartAttributes, TrickleIceSdpFrag},
    rfc8851::Rid,
    rfc8853::Simulcast,
};

use crate::{ice::IceAgent, types::IceMode};

mod answer;
mod codec;
mod extensions;
mod media;
mod offer;
mod remote;
mod respond;
mod tracks;

use rtp_session::clock::local_cname;

pub use answer::{apply_client_offer_answer, apply_whep_answer};
pub use codec::{is_webrtc_audio_codec, webrtc_video_codec, whip_audio_codec};
pub use offer::{
    build_whep_client_offer, build_whep_client_offer_with_extensions, build_whip_client_offer,
    build_whip_client_offer_with_extensions, generate_whep_offer,
    generate_whep_offer_with_extensions,
};
pub use respond::{
    MediaKinds, PreparedClientOffer, negotiate_sdp, negotiate_whep_server_offer_as_client,
};
pub use rtp_formats::codec::mpeg4_generic::parameters::AacHbrParameters;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// WHIP client publishes media to server (Client Offer is `sendonly`, Server Answer is `recvonly`).
    WhipPublish,
    /// WHEP client plays media from server (Server Answer/Offer is `sendonly`, Client Offer/Answer is `recvonly`).
    WhepPlay,
}

/// Negotiated WebRTC DataChannel (`m=application ... UDP/DTLS/SCTP webrtc-datachannel`, RFC 8841).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedDataChannel {
    pub mid: String,
    pub local_sctp_port: u16,
    pub remote_sctp_port: u16,
    pub max_message_size: u64,
}

/// Convert an SDP repair payload type at the same protocol boundary on
/// both endpoints. Invalid values are negotiation errors even when the
/// caller also accepts RTP errors directly for packet operations.
pub fn fec_payload_type(
    pt: u8,
) -> crate::errors::WebRtcProtoResult<rtp_formats::header::PayloadType> {
    Ok(rtp_formats::header::PayloadType::try_from(pt)?)
}

/// Negotiated video Forward Error Correction scheme (`RED+ULPFEC` or `FlexFEC-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NegotiatedVideoFec {
    RedUlpFec {
        red_pt: u8,
        ulpfec_pt: u8,
    },
    FlexFec {
        payload_type: u8,
        ssrc: u32,
        remote_ssrc: Option<u32>,
        repair_window_us: u64,
    },
}

/// Negotiated audio redundancy (`audio/red`, RFC 2198).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedAudioFec {
    pub red_pt: u8,
}

/// Optional local capabilities. An AAC payload is offered only with an
/// explicit RFC 3640 plan, never from the name of the codec alone.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OfferExtensions<'a> {
    pub datachannel: bool,
    pub video_fec: bool,
    pub audio_red: bool,
    pub aac: Option<&'a AacHbrParameters>,
}

/// The actual m= section and primary format in the remote offer or answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteRtpSource {
    pub media_index: usize,
    pub payload: RtpPayloadSource,
}

/// The selected repair format in the primary's media section, together with
/// the apt read from that format's own fmtp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteRtxSource {
    pub payload: RtpPayloadSource,
    pub apt: u8,
}

/// Negotiated RFC 4588 RTX stream associated with a primary media track (`FID` pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedRtx {
    pub payload_type: u8,
    /// Absent on a local offer awaiting its remote answer.
    pub remote_source: Option<RemoteRtxSource>,
    /// Local SSRC used when sending RTX packets.
    pub ssrc: u32,
    /// Remote RTX SSRC advertised via `a=ssrc-group:FID <primary> <rtx>`.
    pub remote_ssrc: Option<u32>,
    /// Optional `rtx-time` advertised in `a=fmtp:<rtx_pt> apt=<pt>;rtx-time=<ms>`.
    pub rtx_time_ms: Option<u32>,
}

/// Maximum simultaneous receive tracks for a single WHIP video media section.
/// Independent of the SDP byte budget. Each accepted layer owns a reorder window.
pub const MAX_SIMULCAST_LAYERS: usize = 8;

/// Negotiated Simulcast layer metadata on a WHIP video track.
#[derive(Clone, PartialEq, Eq)]
pub struct NegotiatedSimulcastLayer {
    pub rid: String,
    pub paused: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_br: Option<u64>,
    pub ssrc: Option<u32>,
    pub rtx_ssrc: Option<u32>,
    pub fec_ssrc: Option<u32>,
}

impl fmt::Debug for NegotiatedSimulcastLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NegotiatedSimulcastLayer")
            .field("paused", &self.paused)
            .field("max_width", &self.max_width)
            .field("max_height", &self.max_height)
            .field("max_br", &self.max_br)
            .finish_non_exhaustive()
    }
}

/// Negotiated RFC 4733 `telephone-event` payload type attached to an audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedTelephoneEvent {
    pub payload_type: u8,
    pub clock_rate: u32,
    pub events: rtp_formats::codec::telephone_event::TelephoneEventFmtp,
}

#[derive(Clone)]
pub struct NegotiatedTrack<C = RtpCodec> {
    pub mid: String,
    pub payload_type: u8,
    /// A locally proposed track has no remote declaration until accepted.
    pub remote_source: Option<RemoteRtpSource>,
    pub clock_rate: u32,
    /// Negotiated SDP `rtpmap` channel count (`encoding_params`) for audio tracks.
    pub channels: Option<u8>,
    pub ssrc: u32,
    pub remote_ssrc: Option<u32>,
    pub codec: C,
    pub fmtp: Option<String>,
    pub rtx: Option<NegotiatedRtx>,
    /// Negotiated same-`m=audio` RFC 4733 `telephone-event` payload type, if any.
    pub telephone_event: Option<NegotiatedTelephoneEvent>,
    /// RFC 8830 `a=msid` bindings on this track.
    pub msids: Vec<Msid>,
    /// Accepted WHIP `a=rid` lines, including a single source without simulcast.
    pub rids: Vec<Rid>,
    /// `a=simulcast` attribute.
    pub simulcast: Option<Simulcast>,
    /// Ordered simulcast slots. An answer may retain just one named layer.
    /// Empty for an ordinary track without simulcast.
    pub simulcast_layers: Vec<NegotiatedSimulcastLayer>,
}

impl<C: fmt::Debug> fmt::Debug for NegotiatedTrack<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NegotiatedTrack")
            .field("codec", &self.codec)
            .field("payload_type", &self.payload_type)
            .field("clock_rate", &self.clock_rate)
            .field("rtx", &self.rtx.is_some())
            .field("simulcast_layers", &self.simulcast_layers.len())
            .finish_non_exhaustive()
    }
}

impl<C> NegotiatedTrack<C> {
    /// Compact display string of all negotiated `a=msid` bindings on this track (e.g. `"s1 v0, s2 v0"`).
    pub fn msid_summary(&self) -> Option<String> {
        if self.msids.is_empty() {
            return None;
        }
        let parts: Vec<String> = self.msids.iter().map(Msid::to_value_string).collect();
        Some(parts.join(", "))
    }

    pub fn map_codec<U>(self, f: impl FnOnce(C) -> U) -> NegotiatedTrack<U> {
        NegotiatedTrack {
            mid: self.mid,
            payload_type: self.payload_type,
            remote_source: self.remote_source,
            clock_rate: self.clock_rate,
            channels: self.channels,
            ssrc: self.ssrc,
            remote_ssrc: self.remote_ssrc,
            codec: f(self.codec),
            fmtp: self.fmtp,
            rtx: self.rtx,
            telephone_event: self.telephone_event,
            msids: self.msids,
            rids: self.rids,
            simulcast: self.simulcast,
            simulcast_layers: self.simulcast_layers,
        }
    }
}

impl NegotiatedTrack<RtpAudioCodec> {
    /// Once SDP has been committed, a different ASC cannot be sent on the
    /// same PT even if both configurations use the same sampling frequency.
    pub fn accepts_config(&self, config: &codec_common::audio::AudioConfig) -> bool {
        if codec_common::audio::AudioCodecCommon::from(config) != self.codec.into() {
            return false;
        }
        self.codec != RtpAudioCodec::Mpeg4Generic
            || AacHbrParameters::from_config(config).is_ok_and(|p| {
                p.clock_rate() == self.clock_rate
                    && Some(p.channels()) == self.channels
                    && self.fmtp.as_deref() == Some(p.fmtp().as_str())
            })
    }

    pub fn accepts_sample(&self, info: &codec_common::audio::AudioFrameInfo) -> bool {
        info.codec_id == self.codec.into()
            && (self.codec != RtpAudioCodec::Mpeg4Generic
                || (info.format.sample_rate.as_hz() == self.clock_rate
                    && Some(info.format.channels.count()) == self.channels))
    }
}

/// Outgoing RFC 8830 `a=msid` and codec preference configuration for WHEP (`sendonly`) sessions.
#[derive(Clone, Default)]
pub struct WhepMsidConfig {
    /// Fallback `MediaStream.id` when no upstream publisher `a=msid` is present.
    pub default_stream_id: Option<String>,
    /// Upstream publisher's video `a=msid` bindings (passthrough for WHIP -> WHEP).
    pub video_msids: Vec<Msid>,
    /// Upstream publisher's audio `a=msid` bindings (passthrough for WHIP -> WHEP).
    pub audio_msids: Vec<Msid>,
    /// Upstream publisher's active video codec (so WHEP negotiates the actual stream codec).
    pub preferred_video_codec: Option<VideoCodecCommon>,
    /// Upstream publisher's active audio codec (so WHEP negotiates Opus/PCMU/PCMA/G722 directly).
    pub preferred_audio_codec: Option<codec_common::audio::AudioCodecCommon>,
    /// Validated source configuration for an MPEG4-GENERIC track.
    pub aac: Option<Box<AacHbrParameters>>,
}

impl fmt::Debug for WhepMsidConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WhepMsidConfig")
            .field("video_msids", &self.video_msids.len())
            .field("audio_msids", &self.audio_msids.len())
            .field("preferred_video_codec", &self.preferred_video_codec)
            .field("preferred_audio_codec", &self.preferred_audio_codec)
            .finish_non_exhaustive()
    }
}

/// Negotiated RFC 8285 RTP header extension local IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NegotiatedExtMap {
    pub mid: Option<u8>,
    pub abs_send_time: Option<u8>,
    pub transport_wide_cc: Option<u8>,
    pub rtp_stream_id: Option<u8>,
    pub repaired_rtp_stream_id: Option<u8>,
}

impl NegotiatedExtMap {
    pub fn is_empty(&self) -> bool {
        self.mid.is_none()
            && self.abs_send_time.is_none()
            && self.transport_wide_cc.is_none()
            && self.rtp_stream_id.is_none()
            && self.repaired_rtp_stream_id.is_none()
    }
}

/// ICE properties shared by the local SDP and subsequent PATCH bodies.
/// Only the tagged MID can change when an answer rejects the proposed tag.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalIce {
    pub bundle_tag: String,
    pub attributes: IceRestartAttributes,
}

impl LocalIce {
    /// Resolve a peer's PATCH or restart response against the transport chosen
    /// by offer/answer before installing candidates or changing ICE generation.
    /// Session-only updates can omit MID on this single transport.
    pub fn parse_remote_fragment(&self, body: &str) -> Result<TrickleIceSdpFrag, SDPError> {
        let fragment = TrickleIceSdpFrag::parse(body)?;
        if fragment
            .mid
            .as_ref()
            .is_some_and(|mid| mid != &self.bundle_tag)
        {
            return Err(SDPError::InvalidAttributeExtension("mid"));
        }
        Ok(fragment)
    }

    /// RFC 9725 §4.3.2: new candidates for the selected BUNDLE transport.
    pub fn trickle_fragment(
        &self,
        ice: &IceAgent,
        candidates: Vec<Candidate>,
    ) -> TrickleIceSdpFrag {
        TrickleIceSdpFrag {
            // LocalDescription advertises credentials on the media sections.
            // RFC 8840 §4.4 preserves this level even for a new ICE generation.
            credentials: ScopedIceCredentials::for_media(
                ice.local_ufrag().to_owned(),
                ice.local_pwd().to_owned(),
            ),
            mid: Some(self.bundle_tag.clone()),
            candidates,
            ..Default::default()
        }
    }

    /// RFC 9725 §4.3.3: replay our own advertised attributes with the new
    /// credentials and replacement candidates, including on server offers.
    pub fn restart_fragment(&self, ice: &IceAgent) -> TrickleIceSdpFrag {
        TrickleIceSdpFrag {
            ice: self.attributes.clone(),
            end_of_candidates: self.attributes.ice_lite,
            ..self.trickle_fragment(ice, ice.local_candidates().cloned().collect())
        }
    }
}

#[derive(Clone)]
pub struct NegotiatedSession {
    pub role: SessionRole,
    pub local_cname: String,
    pub local_ice: LocalIce,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub remote_fingerprint: Option<String>,
    pub remote_candidates: Vec<Candidate>,
    pub dtls_setup: SetupRole,
    pub extmap: NegotiatedExtMap,
    pub transport_cc: bool,
    pub rtcp_rsize: bool,
    pub msid_semantic: MsidSemantic,
    pub video: Option<NegotiatedTrack<RtpVideoCodec>>,
    pub audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    pub video_fec: Option<NegotiatedVideoFec>,
    pub audio_fec: Option<NegotiatedAudioFec>,
    pub datachannel: Option<NegotiatedDataChannel>,
    pub answer_sdp: String,
}

impl fmt::Debug for NegotiatedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NegotiatedSession")
            .field("role", &self.role)
            .field("dtls_setup", &self.dtls_setup)
            .field("remote_candidates", &self.remote_candidates.len())
            .field("video", &self.video)
            .field("audio", &self.audio)
            .finish_non_exhaustive()
    }
}

pub struct NegotiateParams<'a> {
    pub role: SessionRole,
    pub offer_sdp: &'a str,
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub candidate_ips: &'a [IpAddr],
    pub udp_port: u16,
    pub tcp_port: Option<crate::transport::TcpPorts>,
    pub ice_mode: IceMode,
    pub has_video: bool,
    pub has_audio: bool,
    pub whep_msid: WhepMsidConfig,
}

pub struct ServerDescriptionParams<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub candidate_ips: &'a [IpAddr],
    pub udp_port: u16,
    pub tcp_port: Option<crate::transport::TcpPorts>,
    pub ice_mode: IceMode,
    pub has_video: bool,
    pub has_audio: bool,
    pub whep_msid: WhepMsidConfig,
}

/// Client-side Simulcast layer specification for WHIP Offer construction.
#[derive(Clone, PartialEq, Eq)]
pub struct WhipSimulcastLayerSpec {
    pub rid: String,
    pub ssrc: u32,
    pub rtx_ssrc: Option<u32>,
    pub paused: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_br: Option<u64>,
}

impl fmt::Debug for WhipSimulcastLayerSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WhipSimulcastLayerSpec")
            .field("paused", &self.paused)
            .field("max_width", &self.max_width)
            .field("max_height", &self.max_height)
            .field("max_br", &self.max_br)
            .finish_non_exhaustive()
    }
}

impl WhipSimulcastLayerSpec {
    pub fn new(rid: impl Into<String>, ssrc: u32, rtx_ssrc: Option<u32>) -> Self {
        Self {
            rid: rid.into(),
            ssrc,
            rtx_ssrc,
            paused: false,
            max_width: None,
            max_height: None,
            max_br: None,
        }
    }

    pub fn with_resolution(mut self, width: u32, height: u32, max_br: Option<u64>) -> Self {
        self.max_width = Some(width);
        self.max_height = Some(height);
        self.max_br = max_br;
        self
    }

    pub fn with_paused(mut self, paused: bool) -> Self {
        self.paused = paused;
        self
    }
}

/// Parameters for constructing a client WHIP Offer (`a=sendonly`).
pub struct WhipClientOfferParams<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub local_candidates: &'a [Candidate],
    pub stream_id: &'a str,
    pub video_codec: Option<RtpVideoCodec>,
    pub video_fmtp: Option<String>,
    pub enable_video_rtx: bool,
    pub simulcast_layers: &'a [WhipSimulcastLayerSpec],
    pub audio_codec: Option<RtpAudioCodec>,
    pub enable_trickle: bool,
}

/// Parameters for constructing a client WHEP Offer (`a=recvonly`).
pub struct WhepClientOfferParams<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub local_candidates: &'a [Candidate],
    pub want_video: bool,
    pub want_audio: bool,
    pub preferred_video_codec: Option<RtpVideoCodec>,
    pub enable_trickle: bool,
}

/// Parameters for negotiating a server-generated WHEP Offer into a client Answer (`PATCH application/sdp`).
pub struct WhepClientAnswerParams<'a> {
    pub server_offer_sdp: &'a str,
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub local_candidates: &'a [Candidate],
    pub want_video: bool,
    pub want_audio: bool,
}

/// Client-side negotiated WebRTC session state.
#[derive(Clone)]
pub struct ClientNegotiatedSession {
    pub role: SessionRole,
    /// Active media sections of the original offer, before any rejection.
    pub offered: MediaKinds,
    pub local_cname: String,
    pub local_ice: LocalIce,
    /// Client's generated Offer SDP (Client-Offer mode) or Answer SDP (WHEP Server-Offer mode).
    pub local_sdp: String,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub remote_fingerprint: Option<String>,
    pub remote_candidates: Vec<Candidate>,
    pub remote_ice_lite: bool,
    /// Client's negotiated DTLS `a=setup` role (`SetupRole::Active` = DTLS client, `SetupRole::Passive` = DTLS server).
    pub dtls_setup: SetupRole,
    pub extmap: NegotiatedExtMap,
    pub transport_cc: bool,
    pub rtcp_rsize: bool,
    pub msid_semantic: MsidSemantic,
    pub video: Option<NegotiatedTrack<RtpVideoCodec>>,
    pub audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    pub video_fec: Option<NegotiatedVideoFec>,
    pub audio_fec: Option<NegotiatedAudioFec>,
    pub datachannel: Option<NegotiatedDataChannel>,
}

impl fmt::Debug for ClientNegotiatedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientNegotiatedSession")
            .field("role", &self.role)
            .field("dtls_setup", &self.dtls_setup)
            .field("remote_candidates", &self.remote_candidates.len())
            .field("video", &self.video)
            .field("audio", &self.audio)
            .finish_non_exhaustive()
    }
}

/// Build server local host candidates (`UDP` + optional `ICE-TCP` `tcptype passive`) with RFC 8445 §5.1.2.1 priorities.
pub fn build_local_candidates(
    candidate_ips: &[IpAddr],
    udp_port: u16,
    tcp_port: Option<crate::transport::TcpPorts>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (idx, &ip) in candidate_ips.iter().enumerate() {
        out.push(Candidate::udp_host_indexed(idx, ip, udp_port));
        if let Some(tp) = tcp_port.and_then(|ports| ports.for_ip(ip)) {
            out.push(Candidate::tcp_passive_host(idx, ip, tp));
        }
    }
    out
}

/// Build client local host candidates (`UDP` and/or RFC 6544 §4.5 `tcptype active` port `9`).
pub fn build_client_local_candidates(
    candidate_ips: &[IpAddr],
    udp_port: Option<u16>,
    advertise_tcp_active: bool,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (idx, &ip) in candidate_ips.iter().enumerate() {
        if let Some(up) = udp_port {
            out.push(Candidate::udp_host_indexed(idx, ip, up));
        }
        if advertise_tcp_active {
            out.push(Candidate::tcp_active_host(idx, ip, 9));
        }
    }
    out
}

pub(super) fn alloc_distinct_ssrc(used: &[u32], preferred: u32) -> u32 {
    let mut cand = preferred;
    while cand == 0 || used.contains(&cand) {
        cand = cand.wrapping_add(1);
    }
    cand
}

pub(super) fn effective_max_message_size(peer_max: u64) -> u64 {
    if peer_max == 0 {
        crate::sctp::HARD_MAX_MESSAGE_SIZE
    } else {
        peer_max.min(crate::sctp::HARD_MAX_MESSAGE_SIZE)
    }
}

pub(super) fn parse_unique_mid(
    media: &sdp_formats::session::SDPMediaDescription,
    section: &str,
) -> crate::errors::WebRtcProtoResult<Option<String>> {
    use sdp_formats::attributes::extension::SdpAttributeExtension;
    use webrtc_formats::sdp_extension::rfc8843::Mid;
    let mut mids = media
        .attributes
        .iter()
        .filter(|a| a.name().eq_ignore_ascii_case("mid"))
        .map(Mid::try_from_attr);
    let Some(first_mid) = mids.next() else {
        return Ok(None);
    };
    let mid = first_mid?.0;
    if mids.next().is_some() {
        return Err(crate::errors::WebRtcProtoError::Negotiation(format!(
            "{section} contains duplicate a=mid"
        )));
    }
    Ok(Some(mid))
}

pub(super) fn parse_datachannel_attrs(
    media: &sdp_formats::session::SDPMediaDescription,
    default_port: u16,
    default_max: u64,
) -> crate::errors::WebRtcProtoResult<(u16, u64)> {
    use sdp_formats::attributes::extension::SdpAttributeExtension;
    use webrtc_formats::sdp_extension::rfc8841::{MaxMessageSize, SctpPort};
    let mut port = None;
    let mut max_size = None;
    for attr in &media.attributes {
        if attr.name().eq_ignore_ascii_case("sctp-port") {
            if port.is_some() {
                return Err(crate::errors::WebRtcProtoError::Negotiation(
                    "duplicate a=sctp-port attribute".into(),
                ));
            }
            port = Some(SctpPort::try_from_attr(attr)?.0);
        } else if attr.name().eq_ignore_ascii_case("max-message-size") {
            if max_size.is_some() {
                return Err(crate::errors::WebRtcProtoError::Negotiation(
                    "duplicate a=max-message-size attribute".into(),
                ));
            }
            max_size = Some(MaxMessageSize::try_from_attr(attr)?.0);
        }
    }
    Ok((
        port.unwrap_or(default_port),
        max_size.unwrap_or(default_max),
    ))
}

fn validate_bundle(
    video: Option<&NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
    video_fec: Option<NegotiatedVideoFec>,
    audio_fec: Option<NegotiatedAudioFec>,
) -> crate::errors::WebRtcProtoResult<()> {
    // Video, RTX, RED, ULPFEC, audio, telephone-event and audio RED.
    let mut pts: Vec<u8> = Vec::with_capacity(7);
    let mut push = |pt: u8| -> crate::errors::WebRtcProtoResult<()> {
        if !iana_formats::rtp_parameters::is_rfc5761_mux_payload_type(pt) {
            return Err(crate::errors::WebRtcProtoError::Negotiation(
                "selected RTP payload type conflicts with multiplexed RTCP".into(),
            ));
        }
        if pts.contains(&pt) {
            return Err(crate::errors::WebRtcProtoError::Negotiation(
                "conflicting payload types in BUNDLE".into(),
            ));
        }
        pts.push(pt);
        Ok(())
    };
    if let Some(video) = video {
        push(video.payload_type)?;
        if let Some(rtx) = video.rtx {
            push(rtx.payload_type)?;
        }
    }
    if let Some(vf) = video_fec {
        match vf {
            NegotiatedVideoFec::FlexFec { payload_type, .. } => push(payload_type)?,
            NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt } => {
                push(red_pt)?;
                push(ulpfec_pt)?;
            }
        }
    }
    if let Some(audio) = audio {
        push(audio.payload_type)?;
        if let Some(event) = &audio.telephone_event {
            push(event.payload_type)?;
        }
    }
    if let Some(af) = audio_fec {
        push(af.red_pt)?;
    }
    Ok(())
}
