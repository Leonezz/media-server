//! WebRTC SDP Offer -> Answer negotiation for WHIP (publish) and WHEP (play).

use std::net::IpAddr;

use rand::Rng;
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
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc5576::Ssrc,
    rfc5761::{RtcpMux, RtcpRsize},
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8285::{EXTMAP_URI_ABS_SEND_TIME, EXTMAP_URI_MID, EXTMAP_URI_TRANSPORT_WIDE_CC, ExtMap},
    rfc8445::{Candidate, IceLite, IcePwd, IceUfrag},
    rfc8830::Msid,
    rfc8843::{Group, Mid},
};

use crate::errors::{WebRtcServerError, WebRtcServerResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// WHIP client publishes media to server (Answer is `recvonly`).
    WhipPublish,
    /// WHEP client plays media from server (Answer is `sendonly`).
    WhepPlay,
}

#[derive(Debug, Clone)]
pub struct NegotiatedTrack {
    pub mid: String,
    pub payload_type: u8,
    pub clock_rate: u32,
    pub ssrc: u32,
    pub codec_name: String,
    pub fmtp: Option<String>,
}

/// Negotiated RFC 8285 RTP header extension local IDs (preserved from client Offer).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NegotiatedExtMap {
    pub mid: Option<u8>,
    pub abs_send_time: Option<u8>,
    pub transport_wide_cc: Option<u8>,
}

impl NegotiatedExtMap {
    pub fn is_empty(&self) -> bool {
        self.mid.is_none() && self.abs_send_time.is_none() && self.transport_wide_cc.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct NegotiatedSession {
    pub role: SessionRole,
    pub remote_ufrag: String,
    pub remote_pwd: String,
    pub remote_fingerprint: Option<String>,
    pub dtls_setup: SetupRole,
    pub extmap: NegotiatedExtMap,
    pub transport_cc: bool,
    pub video: Option<NegotiatedTrack>,
    pub audio: Option<NegotiatedTrack>,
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
    pub has_video: bool,
    pub has_audio: bool,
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
    let dtls_setup = negotiate_dtls_setup(&offer)?;

    let mut rng = rand::rng();
    let sess_id: u64 = rng.random_range(1_000_000..9_999_999_999);
    let cname = format!("yams-{}", params.local_ufrag);

    let mut answer_media_sections = Vec::with_capacity(offer.media_description.len());
    let mut bundle_mids = Vec::new();
    let mut negotiated_video: Option<NegotiatedTrack> = None;
    let mut negotiated_audio: Option<NegotiatedTrack> = None;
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
            SDPMediaType::Video if params.has_video && negotiated_video.is_none() => match_h264(m)
                .map(|(pt, fmtp)| {
                    let ssrc: u32 = rng.random_range(100_000..u32::MAX);
                    let track = NegotiatedTrack {
                        mid: mid.clone(),
                        payload_type: pt,
                        clock_rate: 90_000,
                        ssrc,
                        codec_name: "H264".to_string(),
                        fmtp,
                    };
                    negotiated_video = Some(track.clone());
                    track
                }),
            SDPMediaType::Audio if params.has_audio && negotiated_audio.is_none() => match_opus(m)
                .map(|(pt, fmtp)| {
                    let ssrc: u32 = rng.random_range(100_000..u32::MAX);
                    let track = NegotiatedTrack {
                        mid: mid.clone(),
                        payload_type: pt,
                        clock_rate: 48_000,
                        ssrc,
                        codec_name: "opus".to_string(),
                        fmtp,
                    };
                    negotiated_audio = Some(track.clone());
                    track
                }),
            _ => None,
        };

        if let Some(track) = matched {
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
            let media_twcc = media_extmap.transport_wide_cc.is_some()
                && offer_supports_transport_cc(m, track.payload_type);
            if media_twcc {
                transport_cc_enabled = true;
            }
            let answer_m = build_accepted_media(
                media_type.clone(),
                &track,
                params.role,
                dtls_setup,
                &media_extmap,
                media_twcc,
                params.local_ufrag,
                params.local_pwd,
                params.cert_fingerprint,
                params.candidate_ips,
                params.udp_port,
                &cname,
            );
            answer_media_sections.push(answer_m);
        } else {
            answer_media_sections.push(build_rejected_media(m, &mid));
        }
    }

    if negotiated_video.is_none() && negotiated_audio.is_none() {
        return Err(WebRtcServerError::Negotiation(
            "no compatible H.264 video or Opus audio codec found in offer".into(),
        ));
    }

    let mut session_attrs = vec![IceLite.into_attr()];
    if !bundle_mids.is_empty() {
        session_attrs.push(Group::bundle(bundle_mids).into_attr());
    }
    session_attrs.push(SDPAttribute::Trivial(SDPTrivialAttribute {
        name: "msid-semantic".to_string(),
        value: Some(" WMS *".to_string()),
    }));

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
        dtls_setup,
        extmap: session_extmap,
        transport_cc: transport_cc_enabled,
        video: negotiated_video,
        audio: negotiated_audio,
        answer_sdp: answer.to_string(),
    })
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

fn match_h264(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    let mut h264_pts: Vec<(u8, Option<String>)> = Vec::new();
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && rtpmap.encoding_name.eq_ignore_ascii_case("H264")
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

    // Prefer packetization-mode=1 + Constrained Baseline (42e01f / 42001f)
    for (pt, fmtp) in &h264_pts {
        if let Some(f) = fmtp
            && f.contains("packetization-mode=1")
            && (f.contains("42e01f") || f.contains("42001f") || f.contains("42e0"))
        {
            return Some((*pt, Some(f.clone())));
        }
    }
    // Next prefer any packetization-mode=1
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
            && rtpmap.encoding_name.eq_ignore_ascii_case("opus")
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

#[allow(clippy::too_many_arguments)]
fn build_accepted_media(
    media_type: SDPMediaType,
    track: &NegotiatedTrack,
    role: SessionRole,
    dtls_setup: SetupRole,
    extmap: &NegotiatedExtMap,
    enable_transport_cc: bool,
    local_ufrag: &str,
    local_pwd: &str,
    cert_fingerprint: &str,
    candidate_ips: &[IpAddr],
    udp_port: u16,
    cname: &str,
) -> SDPMediaDescription {
    let mut attrs = vec![
        Mid(track.mid.clone()).into_attr(),
        RtcpMux.into_attr(),
        RtcpRsize.into_attr(),
        IceUfrag(local_ufrag.to_string()).into_attr(),
        IcePwd(local_pwd.to_string()).into_attr(),
        Fingerprint::sha256(cert_fingerprint).into_attr(),
        Setup(dtls_setup).into_attr(),
    ];

    if let Some(id) = extmap.mid {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_MID).into_attr());
    }
    if let Some(id) = extmap.abs_send_time {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_ABS_SEND_TIME).into_attr());
    }
    if let Some(id) = extmap.transport_wide_cc {
        attrs.push(ExtMap::new(id as u16, EXTMAP_URI_TRANSPORT_WIDE_CC).into_attr());
    }

    match role {
        SessionRole::WhipPublish => {
            attrs.push(SDPAttribute::MediaDirection(MediaDirection::RecvOnly))
        }
        SessionRole::WhepPlay => attrs.push(SDPAttribute::MediaDirection(MediaDirection::SendOnly)),
    }

    if matches!(media_type, SDPMediaType::Video) {
        attrs.push(SDPAttribute::RtpMap(RtpMap {
            payload_type: track.payload_type,
            encoding_name: "H264".to_string(),
            clock_rate: 90_000,
            encoding_params: None,
        }));
        let fmtp_params = track.fmtp.clone().unwrap_or_else(|| {
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_string()
        });
        attrs.push(SDPAttribute::Fmtp(FormatParameters {
            fmt: track.payload_type,
            params: fmtp_params,
        }));
        attrs.push(RtcpFb::nack(track.payload_type).into_attr());
        attrs.push(RtcpFb::nack_pli(track.payload_type).into_attr());
        attrs.push(RtcpFb::ccm_fir(track.payload_type).into_attr());
        attrs.push(RtcpFb::goog_remb(track.payload_type).into_attr());
        if enable_transport_cc {
            attrs.push(RtcpFb::transport_cc(track.payload_type).into_attr());
        }
    } else {
        attrs.push(SDPAttribute::RtpMap(RtpMap {
            payload_type: track.payload_type,
            encoding_name: "opus".to_string(),
            clock_rate: 48_000,
            encoding_params: Some(2),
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

    if role == SessionRole::WhepPlay {
        let track_id = match media_type {
            SDPMediaType::Video => format!("video-{}", track.mid),
            SDPMediaType::Audio => format!("audio-{}", track.mid),
            _ => format!("track-{}", track.mid),
        };
        attrs.push(
            Msid {
                id: cname.to_string(),
                appdata: Some(track_id),
            }
            .into_attr(),
        );
        attrs.push(Ssrc::cname(track.ssrc, cname).into_attr());
    }

    for (i, ip) in candidate_ips.iter().enumerate() {
        attrs.push(Candidate::udp_host((i + 1).to_string(), *ip, udp_port).into_attr());
    }
    attrs.push(SDPAttribute::Trivial(SDPTrivialAttribute {
        name: "end-of-candidates".to_string(),
        value: None,
    }));

    SDPMediaDescription {
        media_line: SDPMediaLine {
            media_type,
            port: SDPRangedPort {
                port: 9,
                range: None,
            },
            protocol: SDPMediaProtocol::Other("UDP/TLS/RTP/SAVPF".to_string()),
            format: vec![track.payload_type.to_string()],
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
m=video 9 UDP/TLS/RTP/SAVPF 96 102\r\n\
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
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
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
    fn test_negotiate_whip_and_whep_answer() {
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
            has_video: true,
            has_audio: true,
        })
        .unwrap();

        assert_eq!(whip.remote_ufrag, "obsUfrag");
        assert_eq!(whip.video.as_ref().unwrap().payload_type, 102);
        assert_eq!(whip.audio.as_ref().unwrap().payload_type, 111);
        assert!(whip.answer_sdp.contains("a=ice-lite"));
        assert!(whip.answer_sdp.contains("a=group:BUNDLE 0 1"));
        assert!(whip.answer_sdp.contains("a=setup:passive"));
        assert!(whip.answer_sdp.contains("a=recvonly"));
        assert!(whip.answer_sdp.contains("typ host"));

        // Verify Answer SDP is valid and parseable by our SDP reader
        let parsed = Sdp::reader().read_from(&whip.answer_sdp).unwrap();
        assert_eq!(parsed.media_description.len(), 2);

        // WHEP should emit sendonly + a=ssrc
        let whep = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: SAMPLE_OFFER,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            has_video: true,
            has_audio: true,
        })
        .unwrap();
        assert!(whep.answer_sdp.contains("a=sendonly"));
        assert!(whep.answer_sdp.contains("a=ssrc:"));
        assert_eq!(whep.dtls_setup, SetupRole::Passive);
    }

    #[test]
    fn test_negotiate_dtls_setup_roles() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        // Offer a=setup:passive -> Answer a=setup:active (RFC 8122 §4)
        let passive_offer = SAMPLE_OFFER.replace("a=setup:actpass", "a=setup:passive");
        let res = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &passive_offer,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            has_video: true,
            has_audio: true,
        })
        .unwrap();
        assert_eq!(res.dtls_setup, SetupRole::Active);
        assert!(res.answer_sdp.contains("a=setup:active"));
        assert!(!res.answer_sdp.contains("a=setup:passive"));

        // Offer a=setup:active -> Answer a=setup:passive
        let active_offer = SAMPLE_OFFER.replace("a=setup:actpass", "a=setup:active");
        let res = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &active_offer,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            has_video: true,
            has_audio: true,
        })
        .unwrap();
        assert_eq!(res.dtls_setup, SetupRole::Passive);
        assert!(res.answer_sdp.contains("a=setup:passive"));

        // Offer a=setup:holdconn -> rejected
        let holdconn_offer = SAMPLE_OFFER.replace("a=setup:actpass", "a=setup:holdconn");
        assert!(
            negotiate_sdp(NegotiateParams {
                role: SessionRole::WhipPublish,
                offer_sdp: &holdconn_offer,
                local_ufrag: "srvUfrag",
                local_pwd: "srvPassword1234567890123",
                cert_fingerprint: fp,
                candidate_ips: &ips,
                udp_port: 8000,
                has_video: true,
                has_audio: true,
            })
            .is_err()
        );
    }

    #[test]
    fn test_negotiate_extmap_and_transport_cc() {
        let offer_with_extmap = format!(
            "{}\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n\
a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=extmap:9 http://example.com/unsupported-ext\r\n\
a=rtcp-fb:102 transport-cc\r\n",
            SAMPLE_OFFER.replacen(
                "a=rtcp-fb:102 nack pli\r\n",
                "a=rtcp-fb:102 nack pli\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n\
a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=extmap:9 http://example.com/unsupported-ext\r\n",
                1
            )
        );
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let res = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &offer_with_extmap,
            local_ufrag: "srvUfrag",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            has_video: true,
            has_audio: true,
        })
        .unwrap();

        assert_eq!(res.extmap.mid, Some(1));
        assert_eq!(res.extmap.abs_send_time, Some(3));
        assert_eq!(res.extmap.transport_wide_cc, Some(5));
        assert!(res.transport_cc);
        assert!(
            res.answer_sdp
                .contains("a=extmap:1 urn:ietf:params:rtp-hdrext:sdes:mid")
        );
        assert!(
            res.answer_sdp
                .contains("a=extmap:3 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time")
        );
        assert!(res.answer_sdp.contains(
            "a=extmap:5 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01"
        ));
        assert!(!res.answer_sdp.contains("unsupported-ext"));
        assert!(res.answer_sdp.contains("a=rtcp-fb:102 transport-cc"));
    }

    #[test]
    fn test_whep_answer_emits_msid_for_video_and_audio() {
        let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let fp = "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00";

        let res = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: SAMPLE_OFFER,
            local_ufrag: "whepUfrg",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: fp,
            candidate_ips: &ips,
            udp_port: 8000,
            has_video: true,
            has_audio: true,
        })
        .unwrap();

        assert!(res.answer_sdp.contains("a=msid:yams-whepUfrg video-0"));
        assert!(res.answer_sdp.contains("a=msid:yams-whepUfrg audio-1"));
    }
}
