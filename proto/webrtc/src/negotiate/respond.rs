//! Negotiate remote offers. Sender identity and video preference depend on
//! the answering endpoint. BUNDLE, codec matching and rejection are shared.

use rand::Rng;
use rtp_formats::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::{extension::SdpAttributeExtension, media_direction::MediaDirection},
    session::{RtpPayload, SDPMediaDescription, SDPMediaType, Sdp},
};
use webrtc_formats::sdp_extension::{
    rfc8830::{Msid, MsidSemantic},
    rfc8843::Mid,
};

use super::{
    ClientNegotiatedSession, NegotiateParams, NegotiatedExtMap, NegotiatedRtx, NegotiatedSession,
    NegotiatedTrack, SessionRole, WhepClientAnswerParams, WhepMsidConfig, build_local_candidates,
    codec::{
        match_first_video_in_media, match_opus, match_rtx_for_pt, match_video_codec, rtp_payloads,
        unsupported_whip_audio,
    },
    media::{LocalDescription, build_rejected_media, has_rtcp_rsize, is_inactive},
    remote::{RemoteKind, RemoteTransport},
    tracks::{
        collect_tracks_msid_semantic, extract_media_msids, extract_media_ssrcs,
        extract_simulcast_info, remote_msid_semantic, resolve_outbound_msids,
    },
};
use crate::{
    errors::{WebRtcProtoError, WebRtcProtoResult},
    types::IceMode,
};

enum Answerer<'a> {
    WhipServer,
    WhepServer(&'a WhepMsidConfig),
    WhepClient,
}

struct Response {
    sdp: String,
    extensions: NegotiatedExtMap,
    rtcp_rsize: bool,
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    msid_semantic: MsidSemantic,
}

impl Answerer<'_> {
    fn msids(
        &self,
        media: &SDPMediaDescription,
        mid: &str,
        ssrc: Option<u32>,
        cname: &str,
    ) -> Vec<Msid> {
        let Self::WhepServer(config) = self else {
            return extract_media_msids(media, ssrc);
        };
        let (upstream, name) = if media.media_line.media_type == SDPMediaType::Video {
            (&config.video_msids, "video")
        } else {
            (&config.audio_msids, "audio")
        };
        resolve_outbound_msids(
            upstream,
            config.default_stream_id.as_deref(),
            cname,
            &format!("{name}-{mid}"),
        )
    }

    fn video(
        &self,
        media: &SDPMediaDescription,
        payloads: &[RtpPayload<'_>],
        mid: &str,
        cname: &str,
    ) -> Option<NegotiatedTrack<RtpVideoCodec>> {
        let (pt, codec, fmtp) = match self {
            Self::WhipServer => match_video_codec(payloads, None),
            Self::WhepServer(config) => match_video_codec(payloads, config.preferred_video_codec),
            Self::WhepClient => match_first_video_in_media(payloads),
        }?;
        let ssrc: u32 = rand::rng().random_range(100_000..u32::MAX - 2);
        let (remote_ssrc, remote_rtx_ssrc) = extract_media_ssrcs(media);
        let rtx = match_rtx_for_pt(payloads, pt, u64::from(codec.clock_rate())).map(
            |(payload_type, rtx_time_ms)| NegotiatedRtx {
                payload_type,
                ssrc: ssrc.wrapping_add(1),
                remote_ssrc: remote_rtx_ssrc,
                rtx_time_ms,
            },
        );
        let (rids, simulcast, simulcast_layers) = if matches!(self, Self::WhipServer) {
            extract_simulcast_info(media)
        } else {
            Default::default()
        };
        Some(NegotiatedTrack {
            mid: mid.to_owned(),
            payload_type: pt,
            clock_rate: codec.clock_rate(),
            ssrc,
            remote_ssrc,
            codec,
            fmtp,
            rtx,
            msids: self.msids(media, mid, remote_ssrc, cname),
            rids,
            simulcast,
            simulcast_layers,
        })
    }

    fn audio(
        &self,
        media: &SDPMediaDescription,
        payloads: &[RtpPayload<'_>],
        mid: &str,
        cname: &str,
    ) -> Option<NegotiatedTrack<RtpAudioCodec>> {
        let (pt, fmtp) = match_opus(payloads)?;
        let (remote_ssrc, _) = extract_media_ssrcs(media);
        Some(NegotiatedTrack {
            mid: mid.to_owned(),
            payload_type: pt,
            clock_rate: RtpAudioCodec::Opus.default_clock_rate(),
            ssrc: rand::rng().random_range(100_000..u32::MAX),
            remote_ssrc,
            codec: RtpAudioCodec::Opus,
            fmtp,
            rtx: None,
            msids: self.msids(media, mid, remote_ssrc, cname),
            rids: Vec::new(),
            simulcast: None,
            simulcast_layers: Vec::new(),
        })
    }

    fn respond(
        &self,
        offer: &Sdp,
        local: &LocalDescription<'_>,
        has_video: bool,
        has_audio: bool,
    ) -> WebRtcProtoResult<Response> {
        enum PendingSection<'a> {
            Accepted {
                track: Box<NegotiatedTrack<RtpCodec>>,
                caps: NegotiatedExtMap,
                mid: String,
            },
            Rejected {
                media: &'a SDPMediaDescription,
                mid: String,
            },
        }
        let mut pending = Vec::with_capacity(offer.media_description.len());
        let mut extensions = NegotiatedExtMap::default();
        let mut video = None;
        let mut audio = None;
        let mut accepted_count = 0usize;
        let (mut missing_video, mut missing_audio) = (false, false);
        let mut all_rtcp_rsize = true;
        let direction = match self {
            Self::WhepServer(_) => MediaDirection::SendOnly,
            Self::WhipServer | Self::WhepClient => MediaDirection::RecvOnly,
        };

        for (idx, media) in offer.media_description.iter().enumerate() {
            let mid = media
                .attributes
                .iter()
                .find_map(|a| Mid::try_from_attr(a).ok())
                .map(|m| m.0)
                .unwrap_or_else(|| idx.to_string());
            // A bundled-only offer can use port zero before its BUNDLE group
            // is accepted. Port zero in an answer always rejects that section.
            let active = !is_inactive(offer, media)
                && (media.media_line.port.port != 0
                    || media.attributes.iter().any(|a| a.name() == "bundle-only"));
            let matched = match media.media_line.media_type {
                // A valid single-kind offer can arrive before the matching
                // source track. Inspect that section using the same PT rules
                // without constructing a provisional, unplayable answer.
                SDPMediaType::Video
                    if active && !has_video && matches!(self, Self::WhepServer(_)) =>
                {
                    missing_video |=
                        match_first_video_in_media(&rtp_payloads(media, idx)?).is_some();
                    None
                }
                SDPMediaType::Audio
                    if active && !has_audio && matches!(self, Self::WhepServer(_)) =>
                {
                    missing_audio |= match_opus(&rtp_payloads(media, idx)?).is_some();
                    None
                }
                SDPMediaType::Video if active && has_video && video.is_none() => {
                    let payloads = rtp_payloads(media, idx)?;
                    self.video(media, &payloads, &mid, &local.cname)
                        .map(|track| {
                            video = Some(track.clone());
                            track.map_codec(RtpCodec::Video)
                        })
                }
                SDPMediaType::Audio if active && has_audio && audio.is_none() => {
                    let payloads = rtp_payloads(media, idx)?;
                    let selected = self.audio(media, &payloads, &mid, &local.cname);
                    // RFC 9725 §4.4.3. Do not create a video-only WHIP
                    // publication when the requested audio is unsupported.
                    if selected.is_none()
                        && matches!(self, Self::WhipServer)
                        && let Some(codec) = unsupported_whip_audio(media, &payloads)
                    {
                        return Err(WebRtcProtoError::UnsupportedWhipAudio(codec));
                    }
                    selected.map(|track| {
                        audio = Some(track.clone());
                        track.map_codec(RtpCodec::Audio)
                    })
                }
                _ => None,
            };
            if let Some(track) = matched {
                let caps = NegotiatedExtMap::for_media(offer, media, track.payload_type);
                extensions.merge(&caps);
                accepted_count += 1;
                all_rtcp_rsize &= has_rtcp_rsize(media);
                pending.push(PendingSection::Accepted {
                    track: Box::new(track),
                    caps,
                    mid,
                });
            } else {
                pending.push(PendingSection::Rejected { media, mid });
            }
        }
        let rtcp_rsize = accepted_count > 0 && all_rtcp_rsize;
        let local = LocalDescription {
            ufrag: local.ufrag,
            pwd: local.pwd,
            fingerprint: local.fingerprint,
            candidates: local.candidates,
            cname: local.cname.clone(),
            setup: local.setup,
            trickle: local.trickle,
            ice_lite: local.ice_lite,
            rtcp_rsize,
        };
        let mut sections = Vec::with_capacity(pending.len());
        let mut bundle_mids = Vec::with_capacity(accepted_count);
        for item in pending {
            match item {
                PendingSection::Accepted { track, caps, mid } => {
                    sections.push(local.media(&track, direction, &caps, bundle_mids.is_empty()));
                    bundle_mids.push(mid);
                }
                PendingSection::Rejected { media, mid } => {
                    sections.push(build_rejected_media(media, &mid)?);
                }
            }
        }
        super::validate_bundle(video.as_ref(), audio.as_ref())?;
        if video.is_none() && audio.is_none() {
            if missing_video || missing_audio {
                return Err(WebRtcProtoError::NoCompatibleWhepTracks {
                    video: missing_video,
                    audio: missing_audio,
                });
            }
            return Err(WebRtcProtoError::Negotiation(
                "no compatible video (H.264/H.265/AV1/VP9/VP8) or audio (Opus) codec found in offer".into(),
            ));
        }
        let (local_semantic, msid_semantic) = match self {
            Self::WhepServer(_) => {
                let local = collect_tracks_msid_semantic(video.as_ref(), audio.as_ref());
                (local.clone(), local)
            }
            Self::WhipServer | Self::WhepClient => (
                MsidSemantic::wms_empty(),
                remote_msid_semantic(offer, video.as_ref(), audio.as_ref()),
            ),
        };
        Ok(Response {
            sdp: local.session(bundle_mids, sections, &local_semantic)?,
            extensions,
            rtcp_rsize,
            video,
            audio,
            msid_semantic,
        })
    }
}

/// Negotiate an incoming WebRTC Offer SDP into a server Answer SDP.
pub fn negotiate_sdp(params: NegotiateParams<'_>) -> WebRtcProtoResult<NegotiatedSession> {
    let offer = Sdp::reader().read_from(params.offer_sdp)?;
    let remote = RemoteTransport::read(&offer, RemoteKind::ClientOffer)?;
    let local_candidates =
        build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);
    let local = LocalDescription {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: &local_candidates,
        cname: format!("yams-{}", params.local_ufrag),
        setup: remote.local_setup,
        trickle: remote.trickle,
        ice_lite: params.ice_mode == IceMode::Lite,
        rtcp_rsize: false,
    };
    let answerer = match params.role {
        SessionRole::WhipPublish => Answerer::WhipServer,
        SessionRole::WhepPlay => Answerer::WhepServer(&params.whep_msid),
    };
    let response = answerer.respond(&offer, &local, params.has_video, params.has_audio)?;
    Ok(NegotiatedSession {
        role: params.role,
        remote_ufrag: remote.ufrag,
        remote_pwd: remote.pwd,
        remote_fingerprint: remote.fingerprint,
        remote_candidates: remote.candidates,
        dtls_setup: remote.local_setup,
        transport_cc: response.extensions.transport_wide_cc.is_some(),
        rtcp_rsize: response.rtcp_rsize,
        extmap: response.extensions,
        msid_semantic: response.msid_semantic,
        video: response.video,
        audio: response.audio,
        answer_sdp: response.sdp,
    })
}

/// Negotiate a server-generated WHEP Offer SDP (from empty `POST`) into a client `a=recvonly` Answer SDP.
pub fn negotiate_whep_server_offer_as_client(
    params: WhepClientAnswerParams<'_>,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    let offer = Sdp::reader().read_from(params.server_offer_sdp)?;
    let remote = RemoteTransport::read(&offer, RemoteKind::ServerOffer)?;
    let local = LocalDescription {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: params.local_candidates,
        cname: format!("yams-cli-{}", params.local_ufrag),
        setup: remote.local_setup,
        trickle: remote.trickle,
        ice_lite: false,
        rtcp_rsize: false,
    };
    let response =
        Answerer::WhepClient.respond(&offer, &local, params.want_video, params.want_audio)?;
    Ok(ClientNegotiatedSession {
        role: SessionRole::WhepPlay,
        local_sdp: response.sdp,
        remote_ufrag: remote.ufrag,
        remote_pwd: remote.pwd,
        remote_fingerprint: remote.fingerprint,
        remote_candidates: remote.candidates,
        remote_ice_lite: remote.ice_lite,
        dtls_setup: remote.local_setup,
        transport_cc: response.extensions.transport_wide_cc.is_some(),
        rtcp_rsize: response.rtcp_rsize,
        extmap: response.extensions,
        msid_semantic: response.msid_semantic,
        video: response.video,
        audio: response.audio,
    })
}
