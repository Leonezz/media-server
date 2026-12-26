//! Negotiate remote offers. Sender identity and video preference depend on
//! the answering endpoint. BUNDLE, codec matching and rejection are shared.

use rand::Rng;
use rtp_formats::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::media_direction::MediaDirection,
    session::{RtpPayload, SDPMediaDescription, SDPMediaProtocol, SDPMediaType, Sdp},
};
use webrtc_formats::sdp_extension::rfc8830::{Msid, MsidSemantic};

use super::{
    ClientNegotiatedSession, NegotiateParams, NegotiatedAudioFec, NegotiatedDataChannel,
    NegotiatedExtMap, NegotiatedRtx, NegotiatedSession, NegotiatedTrack, NegotiatedVideoFec,
    ServerDescriptionParams, SessionRole, WhepClientAnswerParams, WhepMsidConfig,
    build_local_candidates,
    codec::{
        match_audio_codec, match_audio_red, match_first_video_in_media, match_flexfec,
        match_red_ulpfec, match_rtx_for_pt, match_telephone_event, match_video_codec, rtp_payloads,
        unsupported_whip_audio,
    },
    media::{LocalDescription, build_rejected_media, direction, has_rtcp_rsize},
    remote::{RemoteKind, RemoteTransport},
    tracks::{
        collect_tracks_msid_semantic, extract_fec_fr_ssrc, extract_media_msids,
        extract_media_ssrcs, extract_simulcast_info, remote_msid_semantic, resolve_outbound_msids,
    },
};
use crate::{
    errors::{WebRtcProtoError, WebRtcProtoResult},
    sctp::{DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_SCTP_PORT},
    types::IceMode,
};

enum Answerer<'a> {
    WhipServer,
    WhepServer(&'a WhepMsidConfig),
    WhepClient,
}

/// The payload declarations borrow their m= sections. Keep the validated
/// input together until the local publication and its codecs are known.
struct RemoteOffer<'a> {
    sdp: &'a Sdp,
    transport: RemoteTransport,
    payloads: Vec<Option<Vec<RtpPayload<'a>>>>,
}

impl<'a> RemoteOffer<'a> {
    fn read(sdp: &'a Sdp, kind: RemoteKind) -> WebRtcProtoResult<Self> {
        let transport = RemoteTransport::read(sdp, kind)?;
        let mut payloads = Vec::with_capacity(sdp.media_description.len());
        for (index, media) in sdp.media_description.iter().enumerate() {
            // Keep preflight and answer generation on the same set of sections.
            // A WHEP client must be able to receive the selected media.
            let eligible = match direction(sdp, media) {
                MediaDirection::Inactive => false,
                MediaDirection::SendOnly => {
                    !matches!(kind, RemoteKind::ClientOffer(SessionRole::WhepPlay))
                }
                MediaDirection::RecvOnly | MediaDirection::SendRecv => true,
            };
            // A bundled-only offer may use port zero before BUNDLE is accepted.
            let active = matches!(
                media.media_line.media_type,
                SDPMediaType::Audio | SDPMediaType::Video
            ) && eligible
                && (media.media_line.port.port != 0
                    || media.attributes.iter().any(|a| a.name() == "bundle-only"));
            payloads.push(active.then(|| rtp_payloads(media, index)).transpose()?);
        }
        Ok(Self {
            sdp,
            transport,
            payloads,
        })
    }
}

fn incompatible_offer() -> WebRtcProtoError {
    WebRtcProtoError::Negotiation(
        "no compatible video (H.264/H.265/AV1/VP9/VP8) or audio (Opus/PCMU/PCMA/G722) codec found in offer".into(),
    )
}

struct Response {
    sdp: String,
    extensions: NegotiatedExtMap,
    rtcp_rsize: bool,
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    video_fec: Option<NegotiatedVideoFec>,
    audio_fec: Option<NegotiatedAudioFec>,
    datachannel: Option<NegotiatedDataChannel>,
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
        used_ssrcs: &mut Vec<u32>,
    ) -> WebRtcProtoResult<Option<(NegotiatedTrack<RtpVideoCodec>, Option<NegotiatedVideoFec>)>>
    {
        let Some((pt, codec, fmtp)) = (match self {
            Self::WhipServer => match_video_codec(payloads, None),
            Self::WhepServer(config) => match_video_codec(payloads, config.preferred_video_codec),
            Self::WhepClient => match_first_video_in_media(payloads),
        }) else {
            return Ok(None);
        };
        let ssrc =
            super::alloc_distinct_ssrc(used_ssrcs, rand::rng().random_range(100_000..u32::MAX - 3));
        used_ssrcs.push(ssrc);
        let (remote_ssrc, remote_rtx_ssrc) = extract_media_ssrcs(media);
        let rtx = match_rtx_for_pt(payloads, pt, u64::from(codec.clock_rate())).map(
            |(payload_type, rtx_time_ms)| {
                let rtx_ssrc = super::alloc_distinct_ssrc(used_ssrcs, ssrc.wrapping_add(1));
                used_ssrcs.push(rtx_ssrc);
                NegotiatedRtx {
                    payload_type,
                    ssrc: rtx_ssrc,
                    remote_ssrc: remote_rtx_ssrc,
                    rtx_time_ms,
                }
            },
        );
        let (rids, simulcast, simulcast_layers) = if matches!(self, Self::WhipServer) {
            extract_simulcast_info(media)
        } else {
            Default::default()
        };
        for l in &simulcast_layers {
            if let Some(s) = l.ssrc {
                used_ssrcs.push(s);
            }
            if let Some(rs) = l.rtx_ssrc {
                used_ssrcs.push(rs);
            }
            if let Some(fs) = l.fec_ssrc {
                used_ssrcs.push(fs);
            }
        }
        let video_fec = if let Some((payload_type, repair_window_us)) = match_flexfec(payloads)? {
            let remote_fec_ssrc = extract_fec_fr_ssrc(media, remote_ssrc);
            let fec_ssrc = super::alloc_distinct_ssrc(used_ssrcs, ssrc.wrapping_add(2));
            used_ssrcs.push(fec_ssrc);
            Some(NegotiatedVideoFec::FlexFec {
                payload_type,
                ssrc: fec_ssrc,
                remote_ssrc: remote_fec_ssrc,
                repair_window_us,
            })
        } else {
            match_red_ulpfec(payloads)
                .map(|(red_pt, ulpfec_pt)| NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt })
        };
        Ok(Some((
            NegotiatedTrack {
                mid: mid.to_owned(),
                payload_type: pt,
                clock_rate: codec.clock_rate(),
                channels: None,
                ssrc,
                remote_ssrc,
                codec,
                fmtp,
                rtx,
                telephone_event: None,
                msids: self.msids(media, mid, remote_ssrc, cname),
                rids,
                simulcast,
                simulcast_layers,
            },
            video_fec,
        )))
    }

    fn audio(
        &self,
        media: &SDPMediaDescription,
        payloads: &[RtpPayload<'_>],
        mid: &str,
        cname: &str,
        used_ssrcs: &mut Vec<u32>,
    ) -> WebRtcProtoResult<Option<(NegotiatedTrack<RtpAudioCodec>, Option<NegotiatedAudioFec>)>>
    {
        let preferred = match self {
            Self::WhepServer(config) => config.preferred_audio_codec,
            Self::WhipServer | Self::WhepClient => None,
        };
        let Some((pt, codec, clock_rate, channels, fmtp)) =
            match_audio_codec(media, payloads, preferred)
        else {
            return Ok(None);
        };
        let (remote_ssrc, _) = extract_media_ssrcs(media);
        let ssrc =
            super::alloc_distinct_ssrc(used_ssrcs, rand::rng().random_range(100_000..u32::MAX));
        used_ssrcs.push(ssrc);
        let telephone_event = match_telephone_event(payloads, pt);
        let audio_fec = if codec == RtpAudioCodec::Opus {
            match_audio_red(payloads, pt)?.map(|red_pt| NegotiatedAudioFec { red_pt })
        } else {
            None
        };
        Ok(Some((
            NegotiatedTrack {
                mid: mid.to_owned(),
                payload_type: pt,
                clock_rate,
                channels,
                ssrc,
                remote_ssrc,
                codec,
                fmtp,
                rtx: None,
                telephone_event,
                msids: self.msids(media, mid, remote_ssrc, cname),
                rids: Vec::new(),
                simulcast: None,
                simulcast_layers: Vec::new(),
            },
            audio_fec,
        )))
    }

    fn respond(
        &self,
        remote: &RemoteOffer<'_>,
        local: &LocalDescription<'_>,
        has_video: bool,
        has_audio: bool,
    ) -> WebRtcProtoResult<Response> {
        enum PendingSection<'a> {
            Accepted {
                track: Box<NegotiatedTrack<RtpCodec>>,
                caps: NegotiatedExtMap,
                mid: String,
                video_fec: Option<NegotiatedVideoFec>,
                audio_fec: Option<NegotiatedAudioFec>,
            },
            DataChannel {
                dc: NegotiatedDataChannel,
            },
            Rejected {
                media: &'a SDPMediaDescription,
                mid: String,
            },
        }
        let offer = remote.sdp;
        let mut pending = Vec::with_capacity(offer.media_description.len());
        let mut extensions = NegotiatedExtMap::default();
        let mut video = None;
        let mut audio = None;
        let mut video_fec = None;
        let mut audio_fec = None;
        let mut datachannel = None;
        let mut accepted_count = 0usize;
        let (mut missing_video, mut missing_audio) = (false, false);
        let mut all_rtcp_rsize = true;
        let mut used_ssrcs = Vec::new();
        let direction = match self {
            Self::WhepServer(_) => MediaDirection::SendOnly,
            Self::WhipServer | Self::WhepClient => MediaDirection::RecvOnly,
        };

        for (idx, (media, payloads)) in offer
            .media_description
            .iter()
            .zip(&remote.payloads)
            .enumerate()
        {
            let mid = super::parse_unique_mid(media, "offer media section")?
                .unwrap_or_else(|| idx.to_string());
            // A bundled-only offer can use port zero before its BUNDLE group
            // is accepted. Port zero in an answer always rejects that section.
            let is_bundle_only = media.attributes.iter().any(|a| a.name() == "bundle-only");
            let active = super::media::direction(offer, media) != MediaDirection::Inactive
                && (media.media_line.port.port != 0 || is_bundle_only);
            if media.media_line.media_type == SDPMediaType::Application {
                if active
                    && datachannel.is_none()
                    && super::bundle_contains_mid(offer, &mid)?
                    && matches!(media.media_line.protocol, SDPMediaProtocol::UdpDtlsSctp)
                    && media
                        .media_line
                        .format
                        .iter()
                        .any(|f| f == "webrtc-datachannel")
                {
                    let (remote_sctp_port, remote_max) = super::parse_datachannel_attrs(
                        media,
                        DEFAULT_SCTP_PORT,
                        DEFAULT_MAX_MESSAGE_SIZE,
                    )?;
                    let dc = NegotiatedDataChannel {
                        mid: mid.clone(),
                        local_sctp_port: DEFAULT_SCTP_PORT,
                        remote_sctp_port,
                        max_message_size: super::effective_max_message_size(remote_max),
                    };
                    datachannel = Some(dc.clone());
                    pending.push(PendingSection::DataChannel { dc });
                } else {
                    pending.push(PendingSection::Rejected { media, mid });
                }
                continue;
            }
            let matched = match (&media.media_line.media_type, payloads.as_deref()) {
                // A valid single-kind offer can arrive before the matching
                // source track. Inspect that section using the same PT rules
                // without constructing a provisional, unplayable answer.
                (SDPMediaType::Video, Some(payloads))
                    if !has_video && matches!(self, Self::WhepServer(_)) =>
                {
                    missing_video |= match_first_video_in_media(payloads).is_some();
                    None
                }
                (SDPMediaType::Audio, Some(payloads))
                    if !has_audio && matches!(self, Self::WhepServer(_)) =>
                {
                    missing_audio |= match_audio_codec(media, payloads, None).is_some();
                    None
                }
                (SDPMediaType::Video, Some(payloads)) if has_video && video.is_none() => self
                    .video(media, payloads, &mid, &local.cname, &mut used_ssrcs)?
                    .map(|(track, vf)| {
                        video = Some(track.clone());
                        video_fec = vf;
                        (track.map_codec(RtpCodec::Video), vf, None)
                    }),
                (SDPMediaType::Audio, Some(payloads)) if has_audio && audio.is_none() => {
                    let selected =
                        self.audio(media, payloads, &mid, &local.cname, &mut used_ssrcs)?;
                    // RFC 9725 §4.4.3. Do not create a video-only WHIP
                    // publication when the requested audio is unsupported.
                    if selected.is_none()
                        && matches!(self, Self::WhipServer)
                        && let Some(codec) = unsupported_whip_audio(media, payloads)
                    {
                        return Err(WebRtcProtoError::UnsupportedWhipAudio(codec));
                    }
                    selected.map(|(track, af)| {
                        audio = Some(track.clone());
                        audio_fec = af;
                        (track.map_codec(RtpCodec::Audio), None, af)
                    })
                }
                _ => None,
            };
            if let Some((track, vf, af)) = matched {
                let caps = NegotiatedExtMap::for_media(offer, media, track.payload_type);
                extensions.merge(&caps);
                accepted_count += 1;
                all_rtcp_rsize &= has_rtcp_rsize(media);
                pending.push(PendingSection::Accepted {
                    track: Box::new(track),
                    caps,
                    mid,
                    video_fec: vf,
                    audio_fec: af,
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
        let mut bundle_mids =
            Vec::with_capacity(accepted_count + usize::from(datachannel.is_some()));
        for item in pending {
            match item {
                PendingSection::Accepted {
                    track,
                    caps,
                    mid,
                    video_fec: vf,
                    audio_fec: af,
                } => {
                    sections.push(local.media_with_fec(
                        &track,
                        direction,
                        &caps,
                        bundle_mids.is_empty(),
                        vf,
                        af,
                    ));
                    bundle_mids.push(mid);
                }
                PendingSection::DataChannel { dc } => {
                    let mid = dc.mid.clone();
                    sections.push(local.datachannel(&dc, bundle_mids.is_empty()));
                    bundle_mids.push(mid);
                }
                PendingSection::Rejected { media, mid } => {
                    sections.push(build_rejected_media(media, &mid)?);
                }
            }
        }
        super::validate_bundle(video.as_ref(), audio.as_ref(), video_fec, audio_fec)?;
        if video.is_none() && audio.is_none() {
            if missing_video || missing_audio {
                return Err(WebRtcProtoError::NoCompatibleWhepTracks {
                    video: missing_video,
                    audio: missing_audio,
                });
            }
            return Err(incompatible_offer());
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
            video_fec,
            audio_fec,
            datachannel,
            msid_semantic,
        })
    }
}

/// Negotiate an incoming WebRTC Offer SDP into a server Answer SDP.
pub fn negotiate_sdp(params: NegotiateParams<'_>) -> WebRtcProtoResult<NegotiatedSession> {
    let offer = Sdp::parse(params.offer_sdp)?;
    PreparedClientOffer::prepare(&offer, params.role)?.answer(ServerDescriptionParams {
        local_ufrag: params.local_ufrag,
        local_pwd: params.local_pwd,
        cert_fingerprint: params.cert_fingerprint,
        candidate_ips: params.candidate_ips,
        udp_port: params.udp_port,
        tcp_port: params.tcp_port,
        ice_mode: params.ice_mode,
        has_video: params.has_video,
        has_audio: params.has_audio,
        whep_msid: params.whep_msid,
    })
}

/// Receivable media with at least one supported payload in the offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WhepCapabilities {
    pub video: bool,
    pub audio: bool,
}

/// A client offer checked before allocating a source or transport resources.
pub struct PreparedClientOffer<'a> {
    offer: RemoteOffer<'a>,
    role: SessionRole,
}

impl<'a> PreparedClientOffer<'a> {
    pub fn prepare(sdp: &'a Sdp, role: SessionRole) -> WebRtcProtoResult<Self> {
        Ok(Self {
            offer: RemoteOffer::read(sdp, RemoteKind::ClientOffer(role))?,
            role,
        })
    }

    pub fn ice_lite(&self) -> bool {
        self.offer.transport.ice_lite
    }

    /// Check only capabilities independent of the eventual source snapshot.
    pub fn playback_capabilities(&self) -> WebRtcProtoResult<WhepCapabilities> {
        let (mut offered_video, mut offered_audio) = (false, false);
        for (media, payloads) in self
            .offer
            .sdp
            .media_description
            .iter()
            .zip(&self.offer.payloads)
        {
            let Some(payloads) = payloads else { continue };
            match media.media_line.media_type {
                SDPMediaType::Video => {
                    offered_video |= match_first_video_in_media(payloads).is_some()
                }
                SDPMediaType::Audio => {
                    offered_audio |= match_audio_codec(media, payloads, None).is_some()
                }
                _ => {}
            }
        }
        if !offered_video && !offered_audio {
            return Err(incompatible_offer());
        }
        Ok(WhepCapabilities {
            video: offered_video,
            audio: offered_audio,
        })
    }

    pub fn answer(
        self,
        params: ServerDescriptionParams<'_>,
    ) -> WebRtcProtoResult<NegotiatedSession> {
        let Self { offer, role } = self;
        let remote = &offer.transport;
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
        let answerer = match role {
            SessionRole::WhipPublish => Answerer::WhipServer,
            SessionRole::WhepPlay => Answerer::WhepServer(&params.whep_msid),
        };
        let response = answerer.respond(&offer, &local, params.has_video, params.has_audio)?;
        let remote = offer.transport;
        Ok(NegotiatedSession {
            role,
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
            video_fec: response.video_fec,
            audio_fec: response.audio_fec,
            datachannel: response.datachannel,
            answer_sdp: response.sdp,
        })
    }
}

/// Negotiate a server-generated WHEP Offer SDP (from empty `POST`) into a client `a=recvonly` Answer SDP.
pub fn negotiate_whep_server_offer_as_client(
    params: WhepClientAnswerParams<'_>,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    let sdp = Sdp::parse(params.server_offer_sdp)?;
    let offer = RemoteOffer::read(&sdp, RemoteKind::ServerOffer)?;
    let remote = &offer.transport;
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
    let remote = offer.transport;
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
        video_fec: response.video_fec,
        audio_fec: response.audio_fec,
        datachannel: response.datachannel,
    })
}
