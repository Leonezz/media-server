//! WebRTC SDP Offer/Answer negotiation for WHIP (publish), WHEP client-offer,
//! and WHEP server-generated Offer (empty `POST` + `PATCH application/sdp`).

use std::net::IpAddr;

use codec_common::video::VideoCodecCommon;
use iana_formats::media_types::SUBTYPE_RTX;
use rand::Rng;
use rtp_formats::{
    codec::rtx::RtxFmtp,
    payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{
        SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension,
        fmtp::FormatParameters, media_direction::MediaDirection, rtpmap::RtpMap,
    },
    session::{
        SDPAddrType, SDPAddress, SDPConnectionInformation, SDPMediaDescription, SDPMediaLine,
        SDPMediaProtocol, SDPMediaType, SDPNetType, SDPOrigin, SDPRangedPort, SDPTimeInformation,
        Sdp,
    },
};
use server_utils::contracts::webrtc::IceMode;
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics},
    rfc5761::{RtcpMux, RtcpRsize},
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8285::{
        EXTMAP_URI_ABS_SEND_TIME, EXTMAP_URI_MID, EXTMAP_URI_REPAIRED_RTP_STREAM_ID,
        EXTMAP_URI_RTP_STREAM_ID, EXTMAP_URI_TRANSPORT_WIDE_CC, ExtMap,
    },
    rfc8445::{Candidate, IceLite, IceOptions, IcePwd, IceUfrag},
    rfc8830::{Msid, MsidSemantic, sanitize_msid_token},
    rfc8843::{Group, Mid},
    rfc8851::{Rid, RidDirection},
    rfc8853::Simulcast,
};

use crate::errors::{WebRtcServerError, WebRtcServerResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// WHIP client publishes media to server (Answer is `recvonly`).
    WhipPublish,
    /// WHEP client plays media from server (Answer/Offer is `sendonly`).
    WhepPlay,
}

/// Negotiated RFC 4588 RTX stream associated with a primary media track (`FID` pair).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedRtx {
    pub payload_type: u8,
    /// Local SSRC used by server when sending RTX packets (`WHEP` play).
    pub ssrc: u32,
    /// Remote RTX SSRC advertised via `a=ssrc-group:FID <primary> <rtx>` (`WHIP` publish).
    pub remote_ssrc: Option<u32>,
    /// Optional `rtx-time` advertised in `a=fmtp:<rtx_pt> apt=<pt>;rtx-time=<ms>`.
    pub rtx_time_ms: Option<u32>,
}

/// Negotiated Simulcast layer metadata on a WHIP ingress video track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedSimulcastLayer {
    pub rid: String,
    pub paused: bool,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_br: Option<u64>,
    pub ssrc: Option<u32>,
    pub rtx_ssrc: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct NegotiatedTrack<C = RtpCodec> {
    pub mid: String,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub ssrc: u32,
    pub remote_ssrc: Option<u32>,
    pub codec: C,
    pub fmtp: Option<String>,
    pub rtx: Option<NegotiatedRtx>,
    /// RFC 8830 `a=msid` bindings on this track (inbound remote `msid`s on WHIP, outbound local `msid`s on WHEP).
    pub msids: Vec<Msid>,
    /// Offer's `a=rid` lines (when Simulcast is negotiated on WHIP).
    pub rids: Vec<Rid>,
    /// Offer's `a=simulcast` attribute (flipped to `recv` in WHIP Answer).
    pub simulcast: Option<Simulcast>,
    /// Ordered Simulcast layers negotiated on this track (empty for single-layer streams).
    pub simulcast_layers: Vec<NegotiatedSimulcastLayer>,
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
            clock_rate: self.clock_rate,
            ssrc: self.ssrc,
            remote_ssrc: self.remote_ssrc,
            codec: f(self.codec),
            fmtp: self.fmtp,
            rtx: self.rtx,
            msids: self.msids,
            rids: self.rids,
            simulcast: self.simulcast,
            simulcast_layers: self.simulcast_layers,
        }
    }
}

/// Outgoing RFC 8830 `a=msid` and codec preference configuration for WHEP (`sendonly`) sessions.
#[derive(Debug, Clone, Default)]
pub struct WhepMsidConfig {
    /// Fallback `MediaStream.id` when no upstream publisher `a=msid` is present.
    pub default_stream_id: Option<String>,
    /// Upstream publisher's video `a=msid` bindings (passthrough for WHIP -> WHEP).
    pub video_msids: Vec<Msid>,
    /// Upstream publisher's audio `a=msid` bindings (passthrough for WHIP -> WHEP).
    pub audio_msids: Vec<Msid>,
    /// Upstream publisher's active video codec (so WHEP negotiates the actual stream codec).
    pub preferred_video_codec: Option<VideoCodecCommon>,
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

#[derive(Debug, Clone)]
pub struct NegotiatedSession {
    pub role: SessionRole,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub remote_fingerprint: Option<String>,
    pub remote_candidates: Vec<Candidate>,
    pub dtls_setup: SetupRole,
    pub extmap: NegotiatedExtMap,
    pub transport_cc: bool,
    pub msid_semantic: MsidSemantic,
    pub video: Option<NegotiatedTrack<RtpVideoCodec>>,
    pub audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    pub answer_sdp: String,
}

pub struct NegotiateParams<'a> {
    pub role: SessionRole,
    pub offer_sdp: &'a str,
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub candidate_ips: &'a [IpAddr],
    pub udp_port: u16,
    pub tcp_port: Option<u16>,
    pub ice_mode: IceMode,
    pub has_video: bool,
    pub has_audio: bool,
    pub whep_msid: WhepMsidConfig,
}

pub struct WhepOfferParams<'a> {
    pub local_ufrag: &'a str,
    pub local_pwd: &'a str,
    pub cert_fingerprint: &'a str,
    pub candidate_ips: &'a [IpAddr],
    pub udp_port: u16,
    pub tcp_port: Option<u16>,
    pub ice_mode: IceMode,
    pub has_video: bool,
    pub has_audio: bool,
    pub whep_msid: WhepMsidConfig,
}

/// Build local host candidates (`UDP` + optional `ICE-TCP` `tcptype passive`) with RFC 8445 §5.1.2.1 priorities.
pub fn build_local_candidates(
    candidate_ips: &[IpAddr],
    udp_port: u16,
    tcp_port: Option<u16>,
) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (idx, &ip) in candidate_ips.iter().enumerate() {
        out.push(Candidate::udp_host_indexed(idx, ip, udp_port));
        if let Some(tp) = tcp_port {
            out.push(Candidate::tcp_passive_host(idx, ip, tp));
        }
    }
    out
}

/// Negotiate an incoming WebRTC Offer SDP into a server Answer SDP.
pub fn negotiate_sdp(params: NegotiateParams<'_>) -> WebRtcServerResult<NegotiatedSession> {
    let offer = Sdp::reader().read_from(params.offer_sdp)?;

    let remote_ufrag = find_attr::<IceUfrag>(&offer)
        .map(|u| u.0)
        .ok_or_else(|| WebRtcServerError::Negotiation("offer missing a=ice-ufrag".into()))?;
    let remote_pwd = find_attr::<IcePwd>(&offer)
        .map(|p| p.0)
        .ok_or_else(|| WebRtcServerError::Negotiation("offer missing a=ice-pwd".into()))?;
    let remote_fingerprint = find_sha256_fingerprint(&offer);
    let remote_candidates = extract_candidates(&offer);
    let offer_trickle = find_attr::<IceOptions>(&offer).is_some_and(|o| o.has_trickle());
    let dtls_setup = negotiate_dtls_setup(&offer)?;

    let mut rng = rand::rng();
    let sess_id: u64 = rng.random_range(1_000_000..9_999_999_999);
    let cname = format!("yams-{}", params.local_ufrag);
    let local_candidates =
        build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);

    let mut answer_media_sections = Vec::with_capacity(offer.media_description.len());
    let mut bundle_mids = Vec::new();
    let mut negotiated_video: Option<NegotiatedTrack<RtpVideoCodec>> = None;
    let mut negotiated_audio: Option<NegotiatedTrack<RtpAudioCodec>> = None;
    let mut session_extmap = NegotiatedExtMap::default();
    let mut transport_cc_enabled = false;

    for (idx, m) in offer.media_description.iter().enumerate() {
        let mid = m
            .attributes
            .iter()
            .find_map(|a| Mid::try_from_attr(a).ok())
            .map(|m| m.0)
            .unwrap_or_else(|| idx.to_string());

        let media_type = &m.media_line.media_type;
        let matched = match media_type {
            SDPMediaType::Video if params.has_video && negotiated_video.is_none() => {
                let preferred = (params.role == SessionRole::WhepPlay)
                    .then_some(params.whep_msid.preferred_video_codec)
                    .flatten();
                match_video_codec(m, preferred).map(|(pt, codec, fmtp)| {
                    let ssrc: u32 = rng.random_range(100_000..u32::MAX - 2);
                    let rtx_ssrc = ssrc.wrapping_add(1);
                    let (remote_ssrc, remote_rtx_ssrc) = extract_media_ssrcs(m);
                    let rtx = match_rtx_for_pt(m, pt, u64::from(codec.clock_rate())).map(
                        |(rtx_pt, rtx_time_ms)| NegotiatedRtx {
                            payload_type: rtx_pt,
                            ssrc: rtx_ssrc,
                            remote_ssrc: remote_rtx_ssrc,
                            rtx_time_ms,
                        },
                    );
                    let msids = match params.role {
                        SessionRole::WhipPublish => extract_media_msids(m, remote_ssrc),
                        SessionRole::WhepPlay => resolve_outbound_msids(
                            &params.whep_msid.video_msids,
                            params.whep_msid.default_stream_id.as_deref(),
                            &cname,
                            &format!("video-{}", mid),
                        ),
                    };
                    let (rids, simulcast, simulcast_layers) =
                        if params.role == SessionRole::WhipPublish {
                            extract_simulcast_info(m)
                        } else {
                            (Vec::new(), None, Vec::new())
                        };
                    let track = NegotiatedTrack {
                        mid: mid.clone(),
                        payload_type: pt,
                        clock_rate: codec.clock_rate(),
                        ssrc,
                        remote_ssrc,
                        codec,
                        fmtp,
                        rtx,
                        msids,
                        rids,
                        simulcast,
                        simulcast_layers,
                    };
                    negotiated_video = Some(track.clone());
                    track.map_codec(RtpCodec::Video)
                })
            }
            SDPMediaType::Audio if params.has_audio && negotiated_audio.is_none() => match_opus(m)
                .map(|(pt, fmtp)| {
                    let ssrc: u32 = rng.random_range(100_000..u32::MAX);
                    let (remote_ssrc, _) = extract_media_ssrcs(m);
                    let msids = match params.role {
                        SessionRole::WhipPublish => extract_media_msids(m, remote_ssrc),
                        SessionRole::WhepPlay => resolve_outbound_msids(
                            &params.whep_msid.audio_msids,
                            params.whep_msid.default_stream_id.as_deref(),
                            &cname,
                            &format!("audio-{}", mid),
                        ),
                    };
                    let track = NegotiatedTrack {
                        mid: mid.clone(),
                        payload_type: pt,
                        clock_rate: RtpAudioCodec::Opus.default_clock_rate(),
                        ssrc,
                        remote_ssrc,
                        codec: RtpAudioCodec::Opus,
                        fmtp,
                        rtx: None,
                        msids,
                        rids: Vec::new(),
                        simulcast: None,
                        simulcast_layers: Vec::new(),
                    };
                    negotiated_audio = Some(track.clone());
                    track.map_codec(RtpCodec::Audio)
                }),
            _ => None,
        };

        if let Some(track) = matched {
            // RFC 8843 §7.3.2: only the first bundled `m=` section carries `a=candidate` attributes.
            let is_bundle_tag = bundle_mids.is_empty();
            bundle_mids.push(mid.clone());
            let media_extmap = extract_extmap(&offer.attributes, &m.attributes);
            if session_extmap.mid.is_none() {
                session_extmap.mid = media_extmap.mid;
            }
            if session_extmap.abs_send_time.is_none() {
                session_extmap.abs_send_time = media_extmap.abs_send_time;
            }
            if session_extmap.transport_wide_cc.is_none() {
                session_extmap.transport_wide_cc = media_extmap.transport_wide_cc;
            }
            if session_extmap.rtp_stream_id.is_none() {
                session_extmap.rtp_stream_id = media_extmap.rtp_stream_id;
            }
            if session_extmap.repaired_rtp_stream_id.is_none() {
                session_extmap.repaired_rtp_stream_id = media_extmap.repaired_rtp_stream_id;
            }
            let media_twcc = media_extmap.transport_wide_cc.is_some()
                && offer_supports_transport_cc(m, track.payload_type);
            if media_twcc {
                transport_cc_enabled = true;
            }
            let answer_m = build_accepted_media(
                &track,
                params.role,
                dtls_setup,
                &media_extmap,
                media_twcc,
                offer_trickle,
                params.local_ufrag,
                params.local_pwd,
                params.cert_fingerprint,
                if is_bundle_tag {
                    &local_candidates
                } else {
                    &[]
                },
                is_bundle_tag && params.ice_mode == IceMode::Lite,
                &cname,
            );
            answer_media_sections.push(answer_m);
        } else {
            answer_media_sections.push(build_rejected_media(m, &mid));
        }
    }

    if negotiated_video.is_none() && negotiated_audio.is_none() {
        return Err(WebRtcServerError::Negotiation(
            "no compatible video (H.264/VP9/VP8) or audio (Opus) codec found in offer".into(),
        ));
    }

    let mut session_attrs = Vec::new();
    if params.ice_mode == IceMode::Lite {
        session_attrs.push(IceLite.into_attr());
    }
    if offer_trickle {
        session_attrs.push(IceOptions::trickle().into_attr());
    }
    if !bundle_mids.is_empty() {
        session_attrs.push(Group::bundle(bundle_mids).into_attr());
    }
    let (answer_msid_semantic, session_msid_semantic) = match params.role {
        SessionRole::WhipPublish => {
            // RFC 8830 §3.2 & §4: `recvonly` WHIP Answer sends no media streams (`WMS` empty),
            // while recording the publisher's advertised `MsidSemantic` (or derived WMS set) for introspection.
            let remote_sem = offer
                .attributes
                .iter()
                .find_map(|a| MsidSemantic::try_from_attr(a).ok())
                .unwrap_or_else(|| {
                    collect_tracks_msid_semantic(
                        negotiated_video.as_ref(),
                        negotiated_audio.as_ref(),
                    )
                });
            (MsidSemantic::wms_empty(), remote_sem)
        }
        SessionRole::WhepPlay => {
            let local_sem =
                collect_tracks_msid_semantic(negotiated_video.as_ref(), negotiated_audio.as_ref());
            (local_sem.clone(), local_sem)
        }
    };
    session_attrs.push(answer_msid_semantic.into_attr());

    let answer = Sdp {
        version: 0,
        origin: SDPOrigin {
            user_name: "yams".to_string(),
            session_id: sess_id,
            session_version: 2,
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            unicast_address: "127.0.0.1".to_string(),
        },
        session_name: "-".to_string(),
        session_information: None,
        uri: None,
        email_address: Vec::new(),
        phone_number: Vec::new(),
        connection_information: None,
        bandwidth_information: Vec::new(),
        time_information: vec![SDPTimeInformation {
            start_time: 0,
            stop_time: 0,
            repeat_times: Vec::new(),
        }],
        encryption_keys: None,
        attributes: session_attrs,
        media_description: answer_media_sections,
    };

    Ok(NegotiatedSession {
        role: params.role,
        remote_ufrag,
        remote_pwd,
        remote_fingerprint,
        remote_candidates,
        dtls_setup,
        extmap: session_extmap,
        transport_cc: transport_cc_enabled,
        msid_semantic: session_msid_semantic,
        video: negotiated_video,
        audio: negotiated_audio,
        answer_sdp: answer.to_string(),
    })
}

/// Generate a server-initiated WHEP Offer SDP for empty-`POST` requests (`draft-ietf-wish-whep` §4.1).
pub fn generate_whep_offer(params: WhepOfferParams<'_>) -> WebRtcServerResult<NegotiatedSession> {
    if !params.has_video && !params.has_audio {
        return Err(WebRtcServerError::Negotiation(
            "cannot generate WHEP offer with neither video nor audio".into(),
        ));
    }

    let mut rng = rand::rng();
    let sess_id: u64 = rng.random_range(1_000_000..9_999_999_999);
    let cname = format!("yams-{}", params.local_ufrag);
    let local_candidates =
        build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);

    let default_extmap = NegotiatedExtMap {
        mid: Some(1),
        abs_send_time: Some(3),
        transport_wide_cc: Some(5),
        rtp_stream_id: None,
        repaired_rtp_stream_id: None,
    };

    let mut media_sections = Vec::new();
    let mut bundle_mids = Vec::new();
    let mut video_track = None;
    let mut audio_track = None;

    if params.has_video {
        let mid = "0".to_owned();
        let is_first = bundle_mids.is_empty();
        bundle_mids.push(mid.clone());
        let ssrc: u32 = rng.random_range(100_000..u32::MAX - 2);
        let rtx_ssrc = ssrc.wrapping_add(1);
        let msids = resolve_outbound_msids(
            &params.whep_msid.video_msids,
            params.whep_msid.default_stream_id.as_deref(),
            &cname,
            &format!("video-{}", mid),
        );
        let codec = params
            .whep_msid
            .preferred_video_codec
            .and_then(|c| RtpVideoCodec::try_from(c).ok())
            .unwrap_or(RtpVideoCodec::H264);
        let fmtp = match codec {
            RtpVideoCodec::H264 => Some(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
            ),
            RtpVideoCodec::H265 | RtpVideoCodec::Vp8 => None,
            RtpVideoCodec::Vp9 => Some("profile-id=0".to_owned()),
            RtpVideoCodec::Av1 => Some("level-idx=8;profile=0;tier=0".to_owned()),
        };
        let payload_type = codec.default_payload_type();
        let rtx_pt = codec.default_rtx_payload_type();
        let track = NegotiatedTrack {
            mid,
            payload_type,
            clock_rate: codec.clock_rate(),
            ssrc,
            remote_ssrc: None,
            codec,
            fmtp,
            rtx: Some(NegotiatedRtx {
                payload_type: rtx_pt,
                ssrc: rtx_ssrc,
                remote_ssrc: None,
                rtx_time_ms: None,
            }),
            msids,
            rids: Vec::new(),
            simulcast: None,
            simulcast_layers: Vec::new(),
        };
        media_sections.push(build_accepted_media(
            &track,
            SessionRole::WhepPlay,
            SetupRole::Actpass,
            &default_extmap,
            true,
            true,
            params.local_ufrag,
            params.local_pwd,
            params.cert_fingerprint,
            if is_first { &local_candidates } else { &[] },
            is_first && params.ice_mode == IceMode::Lite,
            &cname,
        ));
        video_track = Some(track);
    }

    if params.has_audio {
        let mid = if video_track.is_some() { "1" } else { "0" }.to_owned();
        let is_first = bundle_mids.is_empty();
        bundle_mids.push(mid.clone());
        let msids = resolve_outbound_msids(
            &params.whep_msid.audio_msids,
            params.whep_msid.default_stream_id.as_deref(),
            &cname,
            &format!("audio-{}", mid),
        );
        let track = NegotiatedTrack {
            mid,
            payload_type: RtpAudioCodec::Opus.default_payload_type(),
            clock_rate: RtpAudioCodec::Opus.default_clock_rate(),
            ssrc: rng.random_range(100_000..u32::MAX),
            remote_ssrc: None,
            codec: RtpAudioCodec::Opus,
            fmtp: Some("minptime=10;useinbandfec=1".to_owned()),
            rtx: None,
            msids,
            rids: Vec::new(),
            simulcast: None,
            simulcast_layers: Vec::new(),
        };
        media_sections.push(build_accepted_media(
            &track,
            SessionRole::WhepPlay,
            SetupRole::Actpass,
            &default_extmap,
            true,
            true,
            params.local_ufrag,
            params.local_pwd,
            params.cert_fingerprint,
            if is_first { &local_candidates } else { &[] },
            is_first && params.ice_mode == IceMode::Lite,
            &cname,
        ));
        audio_track = Some(track);
    }

    let mut session_attrs = Vec::new();
    if params.ice_mode == IceMode::Lite {
        session_attrs.push(IceLite.into_attr());
    }
    session_attrs.push(IceOptions::trickle().into_attr());
    session_attrs.push(Group::bundle(bundle_mids).into_attr());
    let msid_semantic = collect_tracks_msid_semantic(video_track.as_ref(), audio_track.as_ref());
    session_attrs.push(msid_semantic.clone().into_attr());

    let offer = Sdp {
        version: 0,
        origin: SDPOrigin {
            user_name: "yams".to_string(),
            session_id: sess_id,
            session_version: 2,
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            unicast_address: "127.0.0.1".to_string(),
        },
        session_name: "-".to_string(),
        session_information: None,
        uri: None,
        email_address: Vec::new(),
        phone_number: Vec::new(),
        connection_information: None,
        bandwidth_information: Vec::new(),
        time_information: vec![SDPTimeInformation {
            start_time: 0,
            stop_time: 0,
            repeat_times: Vec::new(),
        }],
        encryption_keys: None,
        attributes: session_attrs,
        media_description: media_sections,
    };

    Ok(NegotiatedSession {
        role: SessionRole::WhepPlay,
        remote_ufrag: String::new(),
        remote_pwd: String::new(),
        remote_fingerprint: None,
        remote_candidates: Vec::new(),
        dtls_setup: SetupRole::Passive,
        extmap: default_extmap,
        transport_cc: true,
        msid_semantic,
        video: video_track,
        audio: audio_track,
        answer_sdp: offer.to_string(),
    })
}

/// Apply a client SDP Answer (`PATCH application/sdp`) to a pending server-offer WHEP session.
pub fn apply_whep_answer(
    session: &mut NegotiatedSession,
    answer_sdp: &str,
) -> WebRtcServerResult<()> {
    let answer = Sdp::reader().read_from(answer_sdp)?;

    let remote_ufrag = find_attr::<IceUfrag>(&answer)
        .map(|u| u.0)
        .ok_or_else(|| WebRtcServerError::Negotiation("answer missing a=ice-ufrag".into()))?;
    let remote_pwd = find_attr::<IcePwd>(&answer)
        .map(|p| p.0)
        .ok_or_else(|| WebRtcServerError::Negotiation("answer missing a=ice-pwd".into()))?;
    let remote_fingerprint = find_sha256_fingerprint(&answer);
    if remote_fingerprint.is_none() {
        return Err(WebRtcServerError::Negotiation(
            "answer missing a=fingerprint".into(),
        ));
    }

    // Our server Offer sent `a=setup:actpass`; if client Answer chose `passive`, we become `active`!
    let client_setup = find_attr::<Setup>(&answer)
        .map(|s| s.0)
        .unwrap_or(SetupRole::Active);
    let server_setup = match client_setup {
        SetupRole::Passive => SetupRole::Active,
        SetupRole::Active => SetupRole::Passive,
        other => {
            return Err(WebRtcServerError::Negotiation(format!(
                "invalid client answer a=setup:{:?}",
                other
            )));
        }
    };

    let mut merged_extmap = NegotiatedExtMap::default();
    let mut twcc = false;
    for m in &answer.media_description {
        if m.media_line.port.port == 0 {
            match m.media_line.media_type {
                SDPMediaType::Video => session.video = None,
                SDPMediaType::Audio => session.audio = None,
                _ => {}
            }
            continue;
        }
        let media_ext = extract_extmap(&answer.attributes, &m.attributes);
        if merged_extmap.mid.is_none() {
            merged_extmap.mid = media_ext.mid;
        }
        if merged_extmap.abs_send_time.is_none() {
            merged_extmap.abs_send_time = media_ext.abs_send_time;
        }
        if merged_extmap.transport_wide_cc.is_none() {
            merged_extmap.transport_wide_cc = media_ext.transport_wide_cc;
        }
        if media_ext.transport_wide_cc.is_some() {
            twcc = true;
        }
        if matches!(m.media_line.media_type, SDPMediaType::Video)
            && let Some(ref mut v) = session.video
        {
            if let Some((ans_rtx_pt, rtx_time_ms)) = match_rtx_for_pt(m, v.payload_type, 90_000) {
                if let Some(ref mut rtx) = v.rtx {
                    rtx.payload_type = ans_rtx_pt;
                    rtx.rtx_time_ms = rtx_time_ms;
                }
            } else {
                v.rtx = None;
            }
        }
    }

    session.remote_ufrag = remote_ufrag;
    session.remote_pwd = remote_pwd;
    session.remote_fingerprint = remote_fingerprint;
    session.remote_candidates = extract_candidates(&answer);
    session.dtls_setup = server_setup;
    session.extmap = merged_extmap;
    session.transport_cc = twcc;
    session.msid_semantic =
        collect_tracks_msid_semantic(session.video.as_ref(), session.audio.as_ref());
    Ok(())
}

fn extract_candidates(sdp: &Sdp) -> Vec<Candidate> {
    sdp.attributes
        .iter()
        .chain(
            sdp.media_description
                .iter()
                .flat_map(|m| m.attributes.iter()),
        )
        .filter_map(|a| Candidate::try_from_attr(a).ok())
        .collect()
}

fn find_sha256_fingerprint(sdp: &Sdp) -> Option<String> {
    let all_fps = sdp
        .attributes
        .iter()
        .chain(
            sdp.media_description
                .iter()
                .flat_map(|m| m.attributes.iter()),
        )
        .filter_map(|a| Fingerprint::try_from_attr(a).ok());

    let mut fallback = None;
    for fp in all_fps {
        if fp.hash_func.eq_ignore_ascii_case("sha-256") {
            return Some(fp.value);
        }
        if fallback.is_none() {
            fallback = Some(fp.value);
        }
    }
    fallback
}

/// Determine server's DTLS `a=setup` Answer role from client Offer (RFC 4145 §4.1 / RFC 8122 §4).
fn negotiate_dtls_setup(offer: &Sdp) -> WebRtcServerResult<SetupRole> {
    match find_attr::<Setup>(offer).map(|s| s.0) {
        Some(SetupRole::Passive) => Ok(SetupRole::Active),
        Some(SetupRole::Active | SetupRole::Actpass) | None => Ok(SetupRole::Passive),
        Some(SetupRole::Holdconn) => Err(WebRtcServerError::Negotiation(
            "offer a=setup:holdconn is not supported".into(),
        )),
    }
}

fn extract_extmap(
    session_attrs: &[SDPAttribute],
    media_attrs: &[SDPAttribute],
) -> NegotiatedExtMap {
    let mut out = NegotiatedExtMap::default();
    for attr in session_attrs.iter().chain(media_attrs.iter()) {
        if let Ok(ext) = ExtMap::try_from_attr(attr) {
            if ext
                .direction
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("inactive"))
            {
                continue;
            }
            let Ok(id) = u8::try_from(ext.id) else {
                continue;
            };
            if id == 0 {
                continue;
            }
            match ext.uri.as_str() {
                EXTMAP_URI_MID => out.mid = Some(id),
                EXTMAP_URI_ABS_SEND_TIME => out.abs_send_time = Some(id),
                EXTMAP_URI_TRANSPORT_WIDE_CC => out.transport_wide_cc = Some(id),
                EXTMAP_URI_RTP_STREAM_ID => out.rtp_stream_id = Some(id),
                EXTMAP_URI_REPAIRED_RTP_STREAM_ID => out.repaired_rtp_stream_id = Some(id),
                _ => {}
            }
        }
    }
    out
}

fn offer_supports_transport_cc(media: &SDPMediaDescription, pt: u8) -> bool {
    let pt_str = pt.to_string();
    media.attributes.iter().any(|attr| {
        RtcpFb::try_from_attr(attr).is_ok_and(|fb| {
            fb.fb_type.eq_ignore_ascii_case("transport-cc")
                && (fb.payload_type == "*" || fb.payload_type == pt_str)
        })
    })
}

fn find_attr<T: SdpAttributeExtension>(sdp: &Sdp) -> Option<T> {
    if let Some(v) = sdp.attributes.iter().find_map(|a| T::try_from_attr(a).ok()) {
        return Some(v);
    }
    sdp.media_description
        .iter()
        .flat_map(|m| m.attributes.iter())
        .find_map(|a| T::try_from_attr(a).ok())
}

fn find_fmtp_for_pt(media: &SDPMediaDescription, pt: u8) -> Option<String> {
    media.attributes.iter().find_map(|a| {
        if let SDPAttribute::Fmtp(f) = a
            && f.fmt == pt
        {
            Some(f.params.clone())
        } else {
            None
        }
    })
}

fn match_vp8(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpVideoCodec::Vp8.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 90_000
        {
            return Some((
                rtpmap.payload_type,
                find_fmtp_for_pt(media, rtpmap.payload_type),
            ));
        }
    }
    None
}

fn match_vp9(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    let mut vp9_pts: Vec<(u8, Option<String>)> = Vec::new();
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpVideoCodec::Vp9.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 90_000
        {
            vp9_pts.push((
                rtpmap.payload_type,
                find_fmtp_for_pt(media, rtpmap.payload_type),
            ));
        }
    }
    for (pt, fmtp) in &vp9_pts {
        if fmtp
            .as_deref()
            .is_none_or(|f| f.contains("profile-id=0") || !f.contains("profile-id="))
        {
            return Some((*pt, fmtp.clone()));
        }
    }
    vp9_pts.into_iter().next()
}

fn match_hevc(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpVideoCodec::H265.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 90_000
        {
            return Some((
                rtpmap.payload_type,
                find_fmtp_for_pt(media, rtpmap.payload_type),
            ));
        }
    }
    None
}

fn match_av1(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpVideoCodec::Av1.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 90_000
        {
            return Some((
                rtpmap.payload_type,
                find_fmtp_for_pt(media, rtpmap.payload_type),
            ));
        }
    }
    None
}

fn match_video_codec(
    media: &SDPMediaDescription,
    preferred: Option<VideoCodecCommon>,
) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    if let Some(pref) = preferred {
        let codec = RtpVideoCodec::try_from(pref).ok()?;
        return match codec {
            RtpVideoCodec::H264 => match_h264(media),
            RtpVideoCodec::H265 => match_hevc(media),
            RtpVideoCodec::Av1 => match_av1(media),
            RtpVideoCodec::Vp9 => match_vp9(media),
            RtpVideoCodec::Vp8 => match_vp8(media),
        }
        .map(|(pt, fmtp)| (pt, codec, fmtp));
    }

    // Default server codec preference: H.264 -> H.265 -> AV1 -> VP9 -> VP8.
    match_h264(media)
        .map(|(pt, fmtp)| (pt, RtpVideoCodec::H264, fmtp))
        .or_else(|| match_hevc(media).map(|(pt, fmtp)| (pt, RtpVideoCodec::H265, fmtp)))
        .or_else(|| match_av1(media).map(|(pt, fmtp)| (pt, RtpVideoCodec::Av1, fmtp)))
        .or_else(|| match_vp9(media).map(|(pt, fmtp)| (pt, RtpVideoCodec::Vp9, fmtp)))
        .or_else(|| match_vp8(media).map(|(pt, fmtp)| (pt, RtpVideoCodec::Vp8, fmtp)))
}

fn match_h264(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    let mut h264_pts: Vec<(u8, Option<String>)> = Vec::new();
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpVideoCodec::H264.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 90_000
        {
            let fmtp = media.attributes.iter().find_map(|a| {
                if let SDPAttribute::Fmtp(f) = a
                    && f.fmt == rtpmap.payload_type
                {
                    Some(f.params.clone())
                } else {
                    None
                }
            });
            h264_pts.push((rtpmap.payload_type, fmtp));
        }
    }

    for (pt, fmtp) in &h264_pts {
        if let Some(f) = fmtp
            && f.contains("packetization-mode=1")
            && (f.contains("42e01f") || f.contains("42001f") || f.contains("42e0"))
        {
            return Some((*pt, Some(f.clone())));
        }
    }
    for (pt, fmtp) in &h264_pts {
        if let Some(f) = fmtp
            && f.contains("packetization-mode=1")
        {
            return Some((*pt, Some(f.clone())));
        }
    }
    h264_pts.into_iter().next()
}

fn match_opus(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpAudioCodec::Opus.matches_encoding_name(&rtpmap.encoding_name)
            && rtpmap.clock_rate == 48_000
        {
            let fmtp = media.attributes.iter().find_map(|a| {
                if let SDPAttribute::Fmtp(f) = a
                    && f.fmt == rtpmap.payload_type
                {
                    Some(f.params.clone())
                } else {
                    None
                }
            });
            return Some((rtpmap.payload_type, fmtp));
        }
    }
    None
}

/// Find an RFC 4588 `rtx/<clock_rate>` payload type whose `a=fmtp:<rtx_pt> apt=<primary_pt>`
/// associates with `primary_pt`.
fn match_rtx_for_pt(
    media: &SDPMediaDescription,
    primary_pt: u8,
    clock_rate: u64,
) -> Option<(u8, Option<u32>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && rtpmap.encoding_name.eq_ignore_ascii_case(SUBTYPE_RTX)
            && rtpmap.clock_rate == clock_rate
        {
            let matched_fmtp = media.attributes.iter().find_map(|a| {
                if let SDPAttribute::Fmtp(f) = a
                    && f.fmt == rtpmap.payload_type
                    && let Ok(parsed) = f.params.parse::<RtxFmtp>()
                    && parsed.apt == primary_pt
                {
                    Some((rtpmap.payload_type, parsed.rtx_time))
                } else {
                    None
                }
            });
            if matched_fmtp.is_some() {
                return matched_fmtp;
            }
        }
    }
    None
}

/// Extract inbound RFC 8830 `a=msid` attributes from `media`, falling back to RFC 5576
/// `a=ssrc:<primary_ssrc> msid:...` for legacy WHIP publishers that omit media-level `a=msid`.
fn extract_media_msids(media: &SDPMediaDescription, primary_ssrc: Option<u32>) -> Vec<Msid> {
    let mut out = Vec::new();
    for attr in &media.attributes {
        if let Ok(msid) = Msid::try_from_attr(attr)
            && !out.contains(&msid)
        {
            out.push(msid);
        }
    }
    if !out.is_empty() {
        return out;
    }

    for attr in &media.attributes {
        if let Ok(ssrc_attr) = Ssrc::try_from_attr(attr)
            && primary_ssrc.is_none_or(|primary| ssrc_attr.id == primary)
            && let Some(msid) = ssrc_attr.parse_msid()
            && !out.contains(&msid)
        {
            out.push(msid);
        }
    }
    out
}

fn resolve_outbound_msids(
    upstream_msids: &[Msid],
    default_stream_id: Option<&str>,
    cname: &str,
    default_track_id: &str,
) -> Vec<Msid> {
    if !upstream_msids.is_empty() {
        let sanitized_track = sanitize_msid_token(default_track_id, "track0");
        let mut resolved = Vec::with_capacity(upstream_msids.len());
        for m in upstream_msids {
            let id = if m.is_no_stream() {
                "-".to_owned()
            } else {
                sanitize_msid_token(&m.id, "yams-stream")
            };
            let appdata = Some(
                m.appdata
                    .as_deref()
                    .map(|t| sanitize_msid_token(t, &sanitized_track))
                    .unwrap_or_else(|| sanitized_track.clone()),
            );
            let candidate = Msid::new(id, appdata);
            if !resolved.contains(&candidate) {
                resolved.push(candidate);
            }
        }
        return resolved;
    }

    let stream_id = default_stream_id
        .map(|s| sanitize_msid_token(s, "yams-stream"))
        .unwrap_or_else(|| sanitize_msid_token(cname, "yams-stream"));
    let track_id = sanitize_msid_token(default_track_id, "track0");
    vec![Msid::with_track(stream_id, track_id)]
}

fn collect_tracks_msid_semantic(
    video: Option<&NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
) -> MsidSemantic {
    let iter = video
        .into_iter()
        .flat_map(|t| t.msids.iter())
        .chain(audio.into_iter().flat_map(|t| t.msids.iter()));
    MsidSemantic::wms_from_msids(iter)
}

/// Extract RFC 8851/8853 Simulcast layers (`a=rid` + `a=simulcast`) or legacy RFC 5576
/// `a=ssrc-group:SIM` layers from a WHIP Offer `m=video` section.
fn extract_simulcast_info(
    media: &SDPMediaDescription,
) -> (Vec<Rid>, Option<Simulcast>, Vec<NegotiatedSimulcastLayer>) {
    let rids: Vec<Rid> = media
        .attributes
        .iter()
        .filter_map(|a| Rid::try_from_attr(a).ok())
        .filter(|r| r.direction == RidDirection::Send)
        .collect();
    let simulcast = media
        .attributes
        .iter()
        .find_map(|a| Simulcast::try_from_attr(a).ok());

    let fid_pairs: Vec<(u32, u32)> = media
        .attributes
        .iter()
        .filter_map(|a| SsrcGroup::try_from_attr(a).ok())
        .filter_map(|g| g.fid_pair())
        .collect();
    let sim_ssrcs: Vec<u32> = media
        .attributes
        .iter()
        .filter_map(|a| SsrcGroup::try_from_attr(a).ok())
        .find(|g| g.semantics == SsrcGroupSemantics::Sim)
        .map(|g| g.ssrcs)
        .unwrap_or_default();

    let mut layers = Vec::new();
    if let Some(ref sc) = simulcast {
        for (idx, alt) in sc.primary_send_layers().into_iter().enumerate() {
            let rid_meta = rids.iter().find(|r| r.id == alt.rid);
            let ssrc = sim_ssrcs.get(idx).copied();
            let rtx_ssrc = ssrc.and_then(|s| {
                fid_pairs
                    .iter()
                    .find_map(|&(prim, rtx)| (prim == s).then_some(rtx))
            });
            layers.push(NegotiatedSimulcastLayer {
                rid: alt.rid.clone(),
                paused: alt.paused,
                max_width: rid_meta.and_then(Rid::max_width),
                max_height: rid_meta.and_then(Rid::max_height),
                max_br: rid_meta.and_then(Rid::max_br),
                ssrc,
                rtx_ssrc,
            });
        }
    } else if sim_ssrcs.len() >= 2 {
        // Legacy `a=ssrc-group:SIM s1 s2 s3` fallback without `a=simulcast`
        const DEFAULT_NAMES: [&str; 3] = ["h", "m", "l"];
        for (idx, &ssrc) in sim_ssrcs.iter().enumerate() {
            let rid = DEFAULT_NAMES
                .get(idx)
                .map(|s| (*s).to_owned())
                .unwrap_or_else(|| format!("layer{}", idx));
            let rtx_ssrc = fid_pairs
                .iter()
                .find_map(|&(prim, rtx)| (prim == ssrc).then_some(rtx));
            layers.push(NegotiatedSimulcastLayer {
                rid,
                paused: false,
                max_width: None,
                max_height: None,
                max_br: None,
                ssrc: Some(ssrc),
                rtx_ssrc,
            });
        }
    }

    (rids, simulcast, layers)
}

/// Extract `(primary_ssrc, rtx_ssrc)` from `a=ssrc-group:FID` or standalone `a=ssrc` lines.
fn extract_media_ssrcs(media: &SDPMediaDescription) -> (Option<u32>, Option<u32>) {
    for attr in &media.attributes {
        if let Ok(group) = SsrcGroup::try_from_attr(attr)
            && let Some((primary, rtx)) = group.fid_pair()
        {
            return (Some(primary), Some(rtx));
        }
    }
    let first_ssrc = media
        .attributes
        .iter()
        .find_map(|a| Ssrc::try_from_attr(a).ok())
        .map(|s| s.id);
    (first_ssrc, None)
}

#[allow(clippy::too_many_arguments)]
fn build_accepted_media<C: Into<RtpCodec> + Copy>(
    track: &NegotiatedTrack<C>,
    role: SessionRole,
    dtls_setup: SetupRole,
    extmap: &NegotiatedExtMap,
    enable_transport_cc: bool,
    enable_trickle: bool,
    local_ufrag: &str,
    local_pwd: &str,
    cert_fingerprint: &str,
    local_candidates: &[Candidate],
    emit_end_of_candidates: bool,
    cname: &str,
) -> SDPMediaDescription {
    let codec: RtpCodec = track.codec.into();
    let media_type = match codec {
        RtpCodec::Video(_) => SDPMediaType::Video,
        RtpCodec::Audio(_) => SDPMediaType::Audio,
    };
    let mut attrs = vec![
        Mid(track.mid.clone()).into_attr(),
        RtcpMux.into_attr(),
        RtcpRsize.into_attr(),
        IceUfrag(local_ufrag.to_string()).into_attr(),
        IcePwd(local_pwd.to_string()).into_attr(),
    ];
    if enable_trickle {
        attrs.push(IceOptions::trickle().into_attr());
    }
    attrs.push(Fingerprint::sha256(cert_fingerprint).into_attr());
    attrs.push(Setup(dtls_setup).into_attr());

    if let Some(id) = extmap.mid {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_MID).into_attr());
    }
    if let Some(id) = extmap.abs_send_time {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_ABS_SEND_TIME).into_attr());
    }
    if let Some(id) = extmap.transport_wide_cc {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_TRANSPORT_WIDE_CC).into_attr());
    }
    if role == SessionRole::WhipPublish && matches!(media_type, SDPMediaType::Video) {
        if let Some(id) = extmap.rtp_stream_id {
            attrs.push(ExtMap::new(id as u16, EXTMAP_URI_RTP_STREAM_ID).into_attr());
        }
        if let Some(id) = extmap.repaired_rtp_stream_id {
            attrs.push(ExtMap::new(id as u16, EXTMAP_URI_REPAIRED_RTP_STREAM_ID).into_attr());
        }
    }

    match role {
        SessionRole::WhipPublish => {
            attrs.push(SDPAttribute::MediaDirection(MediaDirection::RecvOnly))
        }
        SessionRole::WhepPlay => attrs.push(SDPAttribute::MediaDirection(MediaDirection::SendOnly)),
    }

    match codec {
        RtpCodec::Video(video_codec) => {
            attrs.push(SDPAttribute::RtpMap(RtpMap {
                payload_type: track.payload_type,
                encoding_name: video_codec.as_sdp_name().to_owned(),
                clock_rate: u64::from(track.clock_rate),
                encoding_params: None,
            }));
            let fmtp_params = if video_codec == RtpVideoCodec::H264 {
                Some(track.fmtp.clone().unwrap_or_else(|| {
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_string()
                }))
            } else {
                track.fmtp.clone().filter(|s| !s.trim().is_empty())
            };
            if let Some(params) = fmtp_params {
                attrs.push(SDPAttribute::Fmtp(FormatParameters {
                    fmt: track.payload_type,
                    params,
                }));
            }
            attrs.push(RtcpFb::nack(track.payload_type).into_attr());
            attrs.push(RtcpFb::nack_pli(track.payload_type).into_attr());
            attrs.push(RtcpFb::ccm_fir(track.payload_type).into_attr());
            attrs.push(RtcpFb::goog_remb(track.payload_type).into_attr());
            if enable_transport_cc {
                attrs.push(RtcpFb::transport_cc(track.payload_type).into_attr());
            }
            if let Some(rtx) = track.rtx {
                attrs.push(SDPAttribute::RtpMap(RtpMap {
                    payload_type: rtx.payload_type,
                    encoding_name: SUBTYPE_RTX.to_owned(),
                    clock_rate: u64::from(track.clock_rate),
                    encoding_params: None,
                }));
                let mut rtx_fmtp = RtxFmtp::new(track.payload_type);
                if let Some(ms) = rtx.rtx_time_ms {
                    rtx_fmtp = rtx_fmtp.with_rtx_time(ms);
                }
                attrs.push(SDPAttribute::Fmtp(FormatParameters {
                    fmt: rtx.payload_type,
                    params: rtx_fmtp.to_string(),
                }));
            }
            if role == SessionRole::WhipPublish {
                for rid in &track.rids {
                    // Strip payload-type restrictions from flipped Answer `a=rid:<id> recv` if needed,
                    // or flip directly while preserving valid restriction parameters.
                    attrs.push(Rid::recv(&rid.id).into_attr());
                }
                if let Some(ref sc) = track.simulcast {
                    attrs.push(sc.flipped().into_attr());
                }
            }
        }
        RtpCodec::Audio(audio_codec) => {
            attrs.push(SDPAttribute::RtpMap(RtpMap {
                payload_type: track.payload_type,
                encoding_name: audio_codec.as_sdp_name().to_owned(),
                clock_rate: u64::from(track.clock_rate),
                encoding_params: audio_codec.rtp_channels().map(u64::from),
            }));
            let fmtp_params = track
                .fmtp
                .clone()
                .unwrap_or_else(|| "minptime=10;useinbandfec=1".to_string());
            attrs.push(SDPAttribute::Fmtp(FormatParameters {
                fmt: track.payload_type,
                params: fmtp_params,
            }));
            if enable_transport_cc {
                attrs.push(RtcpFb::transport_cc(track.payload_type).into_attr());
            }
        }
    }

    if role == SessionRole::WhepPlay {
        for msid in &track.msids {
            attrs.push(msid.clone().into_attr());
        }
        if let Some(rtx) = track.rtx {
            attrs.push(SsrcGroup::fid(track.ssrc, rtx.ssrc).into_attr());
        }
        attrs.push(Ssrc::cname(track.ssrc, cname).into_attr());
        if let Some(primary_msid) = track.msids.iter().find(|m| !m.is_no_stream())
            && let Some(stream_id) = primary_msid.stream_id()
        {
            match primary_msid.track_id() {
                Some(track_id) => {
                    attrs.push(Ssrc::msid(track.ssrc, stream_id, track_id).into_attr())
                }
                None => attrs.push(Ssrc::msid_id_only(track.ssrc, stream_id).into_attr()),
            }
        }
        // RFC 4588 / RFC 8830: RTX SSRC carries `cname` only (never `msid`!).
        if let Some(rtx) = track.rtx {
            attrs.push(Ssrc::cname(rtx.ssrc, cname).into_attr());
        }
    }

    for cand in local_candidates {
        attrs.push(cand.clone().into_attr());
    }
    if emit_end_of_candidates {
        attrs.push(SDPAttribute::Trivial(SDPTrivialAttribute {
            name: "end-of-candidates".to_string(),
            value: None,
        }));
    }

    let mut media_formats = vec![track.payload_type.to_string()];
    if let Some(rtx) = track.rtx {
        media_formats.push(rtx.payload_type.to_string());
    }

    SDPMediaDescription {
        media_line: SDPMediaLine {
            media_type,
            port: SDPRangedPort {
                port: 9,
                range: None,
            },
            protocol: SDPMediaProtocol::Other("UDP/TLS/RTP/SAVPF".to_string()),
            format: media_formats,
        },
        media_title: None,
        connection_information: vec![SDPConnectionInformation {
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            connection_address: SDPAddress {
                address: "0.0.0.0".to_string(),
                ttl: None,
                range: None,
            },
        }],
        bandwidth: Vec::new(),
        encryption_key: None,
        attributes: attrs,
    }
}

fn build_rejected_media(offer_m: &SDPMediaDescription, mid: &str) -> SDPMediaDescription {
    let fmt = offer_m
        .media_line
        .format
        .first()
        .cloned()
        .unwrap_or_else(|| "0".to_string());
    SDPMediaDescription {
        media_line: SDPMediaLine {
            media_type: offer_m.media_line.media_type.clone(),
            port: SDPRangedPort {
                port: 0,
                range: None,
            },
            protocol: offer_m.media_line.protocol.clone(),
            format: vec![fmt],
        },
        media_title: None,
        connection_information: vec![SDPConnectionInformation {
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            connection_address: SDPAddress {
                address: "0.0.0.0".to_string(),
                ttl: None,
                range: None,
            },
        }],
        bandwidth: Vec::new(),
        encryption_key: None,
        attributes: vec![
            Mid(mid.to_string()).into_attr(),
            SDPAttribute::MediaDirection(MediaDirection::Inactive),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const SAMPLE_OFFER: &str = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=ice-options:trickle\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 102 103\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:obsUfrag\r\n\
a=ice-pwd:obsPassword12345678901234\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102;rtx-time=3000\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=ssrc-group:FID 111111 222222\r\n\
a=ssrc:111111 cname:obs-client\r\n\
a=ssrc:222222 cname:obs-client\r\n\
a=candidate:1 1 udp 2122260223 192.168.1.10 50000 typ host\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:obsUfrag\r\n\
a=ice-pwd:obsPassword12345678901234\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n";

    #[test]
    fn test_negotiate_whip_and_whep_answer_bundle_and_tcp_candidates() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let whip = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: SAMPLE_OFFER,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: Some(8000),
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();

        assert_eq!(whip.remote_ufrag, "obsUfrag");
        assert_eq!(whip.remote_candidates.len(), 1);
        assert!(whip.answer_sdp.contains("a=ice-lite"));
        assert!(whip.answer_sdp.contains("a=ice-options:trickle"));
        assert!(whip.answer_sdp.contains("tcptype passive"));
        assert!(
            whip.answer_sdp
                .contains("m=video 9 UDP/TLS/RTP/SAVPF 102 103")
        );
        assert!(whip.answer_sdp.contains("a=rtpmap:103 rtx/90000"));
        assert!(whip.answer_sdp.contains("a=fmtp:103 apt=102;rtx-time=3000"));
        let whip_v = whip.video.as_ref().unwrap();
        assert_eq!(whip_v.remote_ssrc, Some(111111));
        assert_eq!(whip_v.rtx.unwrap().payload_type, 103);
        assert_eq!(whip_v.rtx.unwrap().remote_ssrc, Some(222222));

        // Verify BUNDLE single-section candidate placement (only m=0 has candidates, m=1 does not)
        let parsed = Sdp::reader().read_from(&whip.answer_sdp).unwrap();
        let m0_cands = parsed.media_description[0]
            .attributes
            .iter()
            .filter(|a| Candidate::try_from_attr(a).is_ok())
            .count();
        let m1_cands = parsed.media_description[1]
            .attributes
            .iter()
            .filter(|a| Candidate::try_from_attr(a).is_ok())
            .count();
        assert_eq!(m0_cands, 2); // 1 UDP + 1 TCP passive
        assert_eq!(m1_cands, 0);

        // Full ICE mode omits a=ice-lite
        let full_ans = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: SAMPLE_OFFER,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Full,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        assert!(!full_ans.answer_sdp.contains("a=ice-lite"));
        assert!(
            full_ans
                .answer_sdp
                .contains("a=msid-semantic: WMS yams-srvUfrag")
        );
        assert!(full_ans.answer_sdp.contains("a=msid:yams-srvUfrag video-0"));
        assert!(full_ans.answer_sdp.contains("a=msid:yams-srvUfrag audio-1"));
        let full_v = full_ans.video.as_ref().unwrap();
        let full_rtx = full_v.rtx.unwrap();
        assert!(full_ans.answer_sdp.contains(&format!(
            "a=ssrc-group:FID {} {}",
            full_v.ssrc, full_rtx.ssrc
        )));
        assert!(full_ans.answer_sdp.contains(&format!(
            "a=ssrc:{} msid:yams-srvUfrag video-0",
            full_v.ssrc
        )));
        // RTX SSRC must never carry `msid`
        assert!(
            !full_ans
                .answer_sdp
                .contains(&format!("a=ssrc:{} msid:", full_rtx.ssrc))
        );
    }

    #[test]
    fn test_whep_server_offer_and_apply_client_answer() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let mut offer_sess = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepSrvU",
            local_pwd: "whepSrvPwd12345678901234",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: Some(8000),
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig {
                default_stream_id: Some("live/camera:01".to_owned()),
                video_msids: Vec::new(),
                audio_msids: Vec::new(),
                ..Default::default()
            },
        })
        .unwrap();
        assert!(offer_sess.answer_sdp.contains("a=setup:actpass"));
        assert!(offer_sess.answer_sdp.contains("a=sendonly"));
        assert!(
            offer_sess
                .answer_sdp
                .contains("a=msid-semantic: WMS live-camera-01")
        );
        assert!(
            offer_sess
                .answer_sdp
                .contains("a=msid:live-camera-01 video-0")
        );
        assert!(
            offer_sess
                .answer_sdp
                .contains("m=video 9 UDP/TLS/RTP/SAVPF 96 97")
        );
        assert!(offer_sess.answer_sdp.contains("a=rtpmap:97 rtx/90000"));
        assert!(offer_sess.answer_sdp.contains("a=fmtp:97 apt=96"));
        assert!(offer_sess.answer_sdp.contains("a=ssrc-group:FID "));

        let client_answer = "\
v=0\r\n\
o=- 12345 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:cliAnsUf\r\n\
a=ice-pwd:cliAnsPwd123456789012345\r\n\
a=fingerprint:sha-256 BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA\r\n\
a=setup:active\r\n\
a=rtpmap:96 H264/90000\r\n\
m=audio 0 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:1\r\n\
a=inactive\r\n";

        apply_whep_answer(&mut offer_sess, client_answer).unwrap();
        assert_eq!(offer_sess.remote_ufrag, "cliAnsUf");
        assert_eq!(offer_sess.dtls_setup, SetupRole::Passive);
        assert!(offer_sess.video.is_some());
        // Client answer omitted PT 97 RTX -> gracefully downgraded to None!
        assert!(offer_sess.video.as_ref().unwrap().rtx.is_none());
        assert!(offer_sess.audio.is_none()); // rejected by port 0 in client answer
    }

    #[test]
    fn test_rfc8830_multi_msid_no_stream_and_ssrc_fallback() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let whip_offer = "\
v=0\r\n\
o=- 1 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS streamA streamB\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:ufrag1\r\n\
a=ice-pwd:password1234567890123456\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=msid:streamA cam0\r\n\
a=msid:streamB cam0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:ufrag1\r\n\
a=ice-pwd:password1234567890123456\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=ssrc:777888 cname:legacy-pub\r\n\
a=ssrc:777888 msid:- mic0\r\n";

        let whip = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: whip_offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();

        // WHIP recvonly Answer emits empty `a=msid-semantic: WMS` and no `a=msid:` lines
        assert!(whip.answer_sdp.contains("a=msid-semantic: WMS\r\n"));
        assert!(!whip.answer_sdp.contains("a=msid:"));

        // Inbound publisher msids (multi-msid on video + RFC 5576 ssrc fallback with "-" on audio)
        let whip_v = whip.video.as_ref().unwrap();
        assert_eq!(
            whip_v.msids,
            vec![
                Msid::with_track("streamA", "cam0"),
                Msid::with_track("streamB", "cam0"),
            ]
        );
        let whip_a = whip.audio.as_ref().unwrap();
        assert_eq!(whip_a.msids, vec![Msid::no_stream("mic0")]);
        assert_eq!(
            whip.msid_semantic.to_summary_string(),
            "WMS streamA streamB"
        );

        // Forward those exact upstream msids into a WHEP Server-Offer
        let whep_offer = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepU",
            local_pwd: "whepPassword123456789012",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig {
                default_stream_id: Some("live-fallback".to_owned()),
                video_msids: whip_v.msids.clone(),
                audio_msids: whip_a.msids.clone(),
                ..Default::default()
            },
        })
        .unwrap();

        assert!(
            whep_offer
                .answer_sdp
                .contains("a=msid-semantic: WMS streamA streamB\r\n")
        );
        assert!(whep_offer.answer_sdp.contains("a=msid:streamA cam0\r\n"));
        assert!(whep_offer.answer_sdp.contains("a=msid:streamB cam0\r\n"));
        assert!(whep_offer.answer_sdp.contains("a=msid:- mic0\r\n"));
        let whep_a = whep_offer.audio.as_ref().unwrap();
        // No-stream ("-") audio track must NOT emit `a=ssrc:<id> msid:- ...`
        assert!(
            !whep_offer
                .answer_sdp
                .contains(&format!("a=ssrc:{} msid:", whep_a.ssrc))
        );
    }

    #[test]
    fn test_negotiate_whip_simulcast_rfc8851_rfc8853_and_sim_fallback() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let sim_offer = "\
v=0\r\n\
o=- 77 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:simUf\r\n\
a=ice-pwd:simPassword1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n\
a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=rid:h send max-width=1280;max-height=720;max-br=2500000\r\n\
a=rid:m send max-width=640;max-height=360;max-br=800000\r\n\
a=rid:l send max-width=320;max-height=180;max-br=250000\r\n\
a=simulcast:send h;m;~l\r\n";

        let whip = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: sim_offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();

        assert_eq!(whip.extmap.rtp_stream_id, Some(10));
        assert_eq!(whip.extmap.repaired_rtp_stream_id, Some(11));
        assert!(
            whip.answer_sdp
                .contains("a=extmap:10 urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n")
        );
        assert!(
            whip.answer_sdp
                .contains("a=extmap:11 urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id\r\n")
        );
        assert!(whip.answer_sdp.contains("a=rid:h recv\r\n"));
        assert!(whip.answer_sdp.contains("a=rid:m recv\r\n"));
        assert!(whip.answer_sdp.contains("a=rid:l recv\r\n"));
        assert!(whip.answer_sdp.contains("a=simulcast:recv h;m;~l\r\n"));

        let layers = &whip.video.as_ref().unwrap().simulcast_layers;
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0].rid, "h");
        assert_eq!(layers[0].max_width, Some(1280));
        assert!(!layers[0].paused);
        assert_eq!(layers[2].rid, "l");
        assert!(layers[2].paused);
    }

    #[test]
    fn test_vp8_whip_and_whep_offer_negotiation() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let vp8_offer = "\
v=0\r\n\
o=- 99 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 98 99\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:vp8Uf\r\n\
a=ice-pwd:vp8Password1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:98 VP8/90000\r\n\
a=rtpmap:99 rtx/90000\r\n\
a=fmtp:99 apt=98\r\n";

        let whip = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: vp8_offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();

        let v = whip.video.as_ref().unwrap();
        assert_eq!(v.codec, RtpVideoCodec::Vp8);
        assert_eq!(v.payload_type, 98);
        assert_eq!(v.rtx.map(|r| r.payload_type), Some(99));
        assert!(whip.answer_sdp.contains("a=rtpmap:98 VP8/90000\r\n"));
        assert!(!whip.answer_sdp.contains("H264"));

        let whep_offer = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepU",
            local_pwd: "whepPassword123456789012",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig {
                preferred_video_codec: Some(VideoCodecCommon::VP8),
                ..Default::default()
            },
        })
        .unwrap();
        assert_eq!(whep_offer.video.as_ref().unwrap().codec, RtpVideoCodec::Vp8);
        assert!(whep_offer.answer_sdp.contains("a=rtpmap:98 VP8/90000\r\n"));

        let whep_vp9 = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepU9",
            local_pwd: "whepPassword123456789012",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig {
                preferred_video_codec: Some(VideoCodecCommon::VP9),
                ..Default::default()
            },
        })
        .unwrap();
        assert_eq!(whep_vp9.video.as_ref().unwrap().codec, RtpVideoCodec::Vp9);
        assert!(whep_vp9.answer_sdp.contains("a=rtpmap:100 VP9/90000\r\n"));
        assert!(whep_vp9.answer_sdp.contains("a=fmtp:100 profile-id=0\r\n"));

        let whep_hevc = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepU265",
            local_pwd: "whepPassword123456789012",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig {
                preferred_video_codec: Some(VideoCodecCommon::HEVC),
                ..Default::default()
            },
        })
        .unwrap();
        assert_eq!(whep_hevc.video.as_ref().unwrap().codec, RtpVideoCodec::H265);
        assert!(whep_hevc.answer_sdp.contains("a=rtpmap:104 H265/90000\r\n"));

        let whep_av1 = generate_whep_offer(WhepOfferParams {
            local_ufrag: "whepUAv1",
            local_pwd: "whepPassword123456789012",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig {
                preferred_video_codec: Some(VideoCodecCommon::AV1),
                ..Default::default()
            },
        })
        .unwrap();
        assert_eq!(whep_av1.video.as_ref().unwrap().codec, RtpVideoCodec::Av1);
        assert!(whep_av1.answer_sdp.contains("a=rtpmap:106 AV1/90000\r\n"));
        assert!(
            whep_av1
                .answer_sdp
                .contains("a=fmtp:106 level-idx=8;profile=0;tier=0\r\n")
        );
    }
}
