//! Negotiate remote offers. Sender identity and video preference depend on
//! the answering endpoint. BUNDLE, codec matching and rejection are shared.

use rand::Rng;
use rtp_formats::payload_types::{RtpAudioCodec, RtpCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::{extension::SdpAttributeExtension, media_direction::MediaDirection},
    session::{RtpPayload, SDPMediaDescription, SDPMediaProtocol, SDPMediaType, Sdp},
};
use webrtc_formats::sdp_extension::{
    rfc8445::Candidate,
    rfc8830::{Msid, MsidSemantic},
    rfc8843::BundleOnly,
};

use super::{
    ClientNegotiatedSession, NegotiateParams, NegotiatedAudioFec, NegotiatedDataChannel,
    NegotiatedExtMap, NegotiatedSession, NegotiatedTrack, NegotiatedVideoFec, RemoteRtpSource,
    ServerDescriptionParams, SessionRole, WhepClientAnswerParams, WhepMsidConfig,
    build_local_candidates,
    codec::{
        MatchedCodec, match_audio_codec, match_audio_red, match_first_video_in_media,
        match_flexfec, match_red_ulpfec, match_rtx_for_pt, match_telephone_event,
        match_video_codec, rtp_payloads, unsupported_whip_audio,
    },
    media::{
        BundleSection, LocalDescription, build_rejected_media, direction, has_rtcp_rsize,
        ice_attributes,
    },
    remote::{RemoteKind, RemoteTransport, SelectedTransport},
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
    sections: Vec<OfferedSection<'a>>,
}

struct OfferedSection<'a> {
    media_index: usize,
    media: &'a SDPMediaDescription,
    mid: String,
    active: bool,
    payloads: Option<Vec<RtpPayload<'a>>>,
}

impl<'a> RemoteOffer<'a> {
    fn read(sdp: &'a Sdp, kind: RemoteKind) -> WebRtcProtoResult<Self> {
        let transport = RemoteTransport::read(sdp, kind)?;
        let mut sections = Vec::with_capacity(sdp.media_description.len());
        for (index, media) in sdp.media_description.iter().enumerate() {
            // RFC 9143 §6. A zero-port offer carries media only if its
            // actual MID belongs to this group. The fallback identifier
            // for unbundled media cannot create group membership.
            let mid = super::parse_unique_mid(media, "offer media section")?;
            let bundled_only = mid.as_deref().is_some_and(|m| transport.groups_mid(m))
                && media
                    .attributes
                    .iter()
                    .any(|a| BundleOnly::try_from_attr(a).is_ok());
            let direction = direction(sdp, media);
            let active = direction != MediaDirection::Inactive
                && (media.media_line.port.port != 0 || bundled_only);
            let can_receive = !matches!(kind, RemoteKind::ClientOffer(SessionRole::WhepPlay))
                || direction != MediaDirection::SendOnly;
            let rtp = matches!(
                media.media_line.media_type,
                SDPMediaType::Audio | SDPMediaType::Video
            );
            let payloads = (active && can_receive && rtp)
                .then(|| rtp_payloads(media, index))
                .transpose()?;
            sections.push(OfferedSection {
                media_index: index,
                media,
                mid: mid.unwrap_or_else(|| index.to_string()),
                active,
                payloads,
            });
        }
        Ok(Self {
            sdp,
            transport,
            sections,
        })
    }
}

fn incompatible_offer() -> WebRtcProtoError {
    WebRtcProtoError::Negotiation(
        "no compatible video (H.264/H.265/AV1/VP9/VP8) or audio (Opus/PCMU/PCMA/G722/AAC-hbr) codec found in offer".into(),
    )
}

/// Local inputs known before the offer's transport and DTLS role are chosen.
struct LocalEndpoint<'a> {
    ufrag: &'a str,
    pwd: &'a str,
    fingerprint: &'a str,
    candidates: &'a [Candidate],
    ice_mode: IceMode,
}

struct Response {
    sdp: String,
    local_cname: String,
    local_ice: super::LocalIce,
    remote: SelectedTransport,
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
        local_ufrag: &str,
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
            local_ufrag,
            &format!("{name}-{mid}"),
        )
    }

    fn video(
        &self,
        section: &OfferedSection<'_>,
        payloads: &[RtpPayload<'_>],
        local_ufrag: &str,
        used_ssrcs: &mut Vec<u32>,
    ) -> WebRtcProtoResult<Option<(NegotiatedTrack<RtpVideoCodec>, Option<NegotiatedVideoFec>)>>
    {
        let media = section.media;
        let mid = section.mid.as_str();
        let Some(MatchedCodec {
            pt,
            codec,
            fmtp,
            source,
            ..
        }) = (match self {
            Self::WhipServer => match_video_codec(payloads, None),
            Self::WhepServer(config) => match_video_codec(payloads, config.preferred_video_codec),
            Self::WhepClient => match_first_video_in_media(payloads),
        })
        else {
            return Ok(None);
        };
        let ssrc =
            super::alloc_distinct_ssrc(used_ssrcs, rand::rng().random_range(100_000..u32::MAX - 3));
        used_ssrcs.push(ssrc);
        let (remote_ssrc, remote_rtx_ssrc) = extract_media_ssrcs(media);
        let rtx = match_rtx_for_pt(payloads, pt, u64::from(codec.clock_rate())).map(|matched| {
            let rtx_ssrc = super::alloc_distinct_ssrc(used_ssrcs, ssrc.wrapping_add(1));
            used_ssrcs.push(rtx_ssrc);
            matched.bind(rtx_ssrc, remote_rtx_ssrc)
        });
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
        } else if matches!(self, Self::WhepServer(_)) && codec == RtpVideoCodec::H265 {
            // Some WebRTC HEVC receivers account for RED repair sequence
            // numbers outside their H.26x packet buffer. Even a one-packet
            // P picture then looks discontinuous. RFC 5109 §14.3 permits
            // declining the optional pair. Keep the selected media and
            // associated RTX, and prefer separate-SSRC FlexFEC above.
            None
        } else {
            match_red_ulpfec(payloads)
                .map(|(red_pt, ulpfec_pt)| NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt })
        };
        Ok(Some((
            NegotiatedTrack {
                mid: mid.to_owned(),
                payload_type: pt,
                remote_source: Some(RemoteRtpSource {
                    media_index: section.media_index,
                    payload: source,
                }),
                clock_rate: codec.clock_rate(),
                channels: None,
                ssrc,
                remote_ssrc,
                codec,
                fmtp,
                rtx,
                telephone_event: None,
                msids: self.msids(media, mid, remote_ssrc, local_ufrag),
                rids,
                simulcast,
                simulcast_layers,
            },
            video_fec,
        )))
    }

    fn audio(
        &self,
        section: &OfferedSection<'_>,
        payloads: &[RtpPayload<'_>],
        local_ufrag: &str,
        used_ssrcs: &mut Vec<u32>,
    ) -> WebRtcProtoResult<Option<(NegotiatedTrack<RtpAudioCodec>, Option<NegotiatedAudioFec>)>>
    {
        let media = section.media;
        let mid = section.mid.as_str();
        let preferred = match self {
            Self::WhepServer(config) => Some(*config),
            Self::WhipServer | Self::WhepClient => None,
        };
        let Some(MatchedCodec {
            pt,
            codec,
            clock_rate,
            channels,
            fmtp,
            source,
        }) = match_audio_codec(media, payloads, preferred)
        else {
            return Ok(None);
        };
        let (remote_ssrc, _) = extract_media_ssrcs(media);
        let ssrc =
            super::alloc_distinct_ssrc(used_ssrcs, rand::rng().random_range(100_000..u32::MAX));
        used_ssrcs.push(ssrc);
        let telephone_event = match_telephone_event(payloads, pt, clock_rate);
        let audio_fec = if codec == RtpAudioCodec::Opus {
            match_audio_red(payloads, pt)?.map(|red_pt| NegotiatedAudioFec { red_pt })
        } else {
            None
        };
        Ok(Some((
            NegotiatedTrack {
                mid: mid.to_owned(),
                payload_type: pt,
                remote_source: Some(RemoteRtpSource {
                    media_index: section.media_index,
                    payload: source,
                }),
                clock_rate,
                channels,
                ssrc,
                remote_ssrc,
                codec,
                fmtp,
                rtx: None,
                telephone_event,
                msids: self.msids(media, mid, remote_ssrc, local_ufrag),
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
        local: LocalEndpoint<'_>,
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
            InactiveTransport {
                kind: SDPMediaType,
                mid: String,
                payload: RtpPayload<'a>,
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
        let (direction, remote_direction) = match self {
            Self::WhepServer(_) => (MediaDirection::SendOnly, MediaDirection::RecvOnly),
            Self::WhipServer | Self::WhepClient => {
                (MediaDirection::RecvOnly, MediaDirection::SendOnly)
            }
        };

        for section in &remote.sections {
            let media = section.media;
            let mid = section.mid.clone();
            let active = section.active;
            let payloads = &section.payloads;
            if media.media_line.media_type == SDPMediaType::Application {
                if active
                    && datachannel.is_none()
                    && remote.transport.bundle_contains_mid(&mid)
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
            let capabilities = |pt| NegotiatedExtMap::for_media(offer, media, pt, remote_direction);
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
                    .video(section, payloads, local.ufrag, &mut used_ssrcs)?
                    .map(|(mut track, vf)| {
                        let caps = capabilities(track.payload_type);
                        if track.simulcast.is_none() && caps.rtp_stream_id.is_none() {
                            track.rids.clear();
                        }
                        video = Some(track.clone());
                        video_fec = vf;
                        (track.map_codec(RtpCodec::Video), vf, None, caps)
                    }),
                (SDPMediaType::Audio, Some(payloads)) if has_audio && audio.is_none() => {
                    let selected = self.audio(section, payloads, local.ufrag, &mut used_ssrcs)?;
                    // RFC 9725 §4.4.3. Do not create a video-only WHIP
                    // publication when the requested audio is unsupported.
                    if selected.is_none()
                        && matches!(self, Self::WhipServer)
                        && let Some(codec) = unsupported_whip_audio(media, payloads)
                    {
                        return Err(WebRtcProtoError::UnsupportedWhipAudio(codec));
                    }
                    selected.map(|(track, af)| {
                        let caps = capabilities(track.payload_type);
                        audio = Some(track.clone());
                        audio_fec = af;
                        (track.map_codec(RtpCodec::Audio), None, af, caps)
                    })
                }
                _ => None,
            };
            if let Some((track, vf, af, caps)) = matched {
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
                if active
                    && matches!(self, Self::WhipServer)
                    && ((has_audio && media.media_line.media_type == SDPMediaType::Audio)
                        || (has_video && media.media_line.media_type == SDPMediaType::Video))
                {
                    // RFC 9725 §4.4.3 recommends rejecting a failed WHIP POST.
                    // Excluded media is not a payload processing failure.
                    return Err(incompatible_offer());
                }
                pending.push(PendingSection::Rejected { media, mid });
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
        // The source or the player may choose only one of the proposed
        // kinds. If all selected media are bundle-only, keep the initial
        // WHEP tag inactive (RFC 3264 §6.1). Never promote a zero-port
        // member to a transport or count an inactive tag as a selected track.
        let has_transport = pending
            .iter()
            .zip(&offer.media_description)
            .any(|(item, media)| {
                media.media_line.port.port != 0 && !matches!(item, PendingSection::Rejected { .. })
            });
        if !has_transport && !matches!(self, Self::WhipServer) {
            for (index, item) in pending.iter_mut().enumerate() {
                let PendingSection::Rejected { media, mid } = item else {
                    continue;
                };
                if media.media_line.port.port == 0 || !remote.transport.is_bundle_tag(mid) {
                    continue;
                }
                // An unsupported codec is never an excuse to borrow a
                // rejected transport. Direction alone can be made inactive.
                let parsed;
                let payloads = match remote.sections[index].payloads.as_deref() {
                    Some(payloads) => payloads,
                    None => {
                        parsed = rtp_payloads(media, index)?;
                        &parsed
                    }
                };
                let pt = match media.media_line.media_type {
                    SDPMediaType::Video => match_first_video_in_media(payloads).map(|p| p.pt),
                    SDPMediaType::Audio => match_audio_codec(media, payloads, None).map(|p| p.pt),
                    _ => None,
                };
                if let Some(payload) = payloads.iter().find(|p| Some(p.map.payload_type) == pt) {
                    all_rtcp_rsize &= has_rtcp_rsize(media);
                    *item = PendingSection::InactiveTransport {
                        kind: media.media_line.media_type.clone(),
                        mid: std::mem::take(mid),
                        payload: *payload,
                    };
                }
                break;
            }
        }
        let rtcp_rsize = accepted_count > 0 && all_rtcp_rsize;
        // Keep the original m= sections alongside their accepted MIDs. The
        // selected transport can differ from both the first m= and proposed tag.
        let accepted = pending
            .iter()
            .zip(&offer.media_description)
            .filter_map(|(item, media)| match item {
                PendingSection::Accepted { mid, .. }
                | PendingSection::InactiveTransport { mid, .. } => Some((mid.as_str(), media)),
                PendingSection::DataChannel { dc } => Some((dc.mid.as_str(), media)),
                PendingSection::Rejected { .. } => None,
            });
        let remote = remote.transport.select_transport(offer, accepted)?;
        let local = LocalDescription {
            ufrag: local.ufrag,
            pwd: local.pwd,
            fingerprint: local.fingerprint,
            candidates: local.candidates,
            cname: super::local_cname(),
            setup: remote.local_setup,
            ice: ice_attributes(remote.trickle, local.ice_mode),
            rtcp_rsize,
        };
        let mut sections = Vec::with_capacity(pending.len());
        let mut bundle_mids =
            Vec::with_capacity(accepted_count + usize::from(datachannel.is_some()));
        let mut add_mid = |mid: String| {
            let tagged = remote.bundle_tag == mid;
            if tagged {
                bundle_mids.insert(0, mid);
            } else {
                bundle_mids.push(mid);
            }
            if tagged {
                BundleSection::Tagged
            } else {
                BundleSection::Member
            }
        };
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
                        add_mid(mid),
                        vf,
                        af,
                    ));
                }
                PendingSection::DataChannel { dc } => {
                    sections.push(local.datachannel(&dc, add_mid(dc.mid.clone())));
                }
                PendingSection::InactiveTransport { kind, mid, payload } => {
                    let section = local.inactive_transport(kind, &mid, payload);
                    let placement = add_mid(mid);
                    debug_assert!(placement == BundleSection::Tagged);
                    sections.push(section);
                }
                PendingSection::Rejected { media, mid } => {
                    sections.push(build_rejected_media(media, &mid)?);
                }
            }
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
        let (sdp, local_ice) = local.session(bundle_mids, sections, &local_semantic)?;
        Ok(Response {
            sdp,
            local_cname: local.cname,
            local_ice,
            remote,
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

/// Track kinds at a specific offer, negotiation or media delivery milestone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct MediaKinds {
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
    pub fn playback_capabilities(&self) -> WebRtcProtoResult<MediaKinds> {
        let (mut offered_video, mut offered_audio) = (false, false);
        for section in &self.offer.sections {
            let Some(payloads) = &section.payloads else {
                continue;
            };
            let media = section.media;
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
        Ok(MediaKinds {
            video: offered_video,
            audio: offered_audio,
        })
    }

    pub fn answer(
        self,
        params: ServerDescriptionParams<'_>,
    ) -> WebRtcProtoResult<NegotiatedSession> {
        let Self { offer, role } = self;
        let local_candidates =
            build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);
        let local = LocalEndpoint {
            ufrag: params.local_ufrag,
            pwd: params.local_pwd,
            fingerprint: params.cert_fingerprint,
            candidates: &local_candidates,
            ice_mode: params.ice_mode,
        };
        let answerer = match role {
            SessionRole::WhipPublish => Answerer::WhipServer,
            SessionRole::WhepPlay => Answerer::WhepServer(&params.whep_msid),
        };
        let response = answerer.respond(&offer, local, params.has_video, params.has_audio)?;
        let remote = response.remote;
        Ok(NegotiatedSession {
            role,
            local_cname: response.local_cname,
            local_ice: response.local_ice,
            remote_ufrag: remote.credentials.ufrag,
            remote_pwd: remote.credentials.pwd,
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
    let local = LocalEndpoint {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: params.local_candidates,
        ice_mode: IceMode::Full,
    };
    let response =
        Answerer::WhepClient.respond(&offer, local, params.want_video, params.want_audio)?;
    let mut offered = MediaKinds::default();
    for section in &offer.sections {
        if section.payloads.is_some() {
            let medium = section.media;
            offered.video |= medium.media_line.media_type == SDPMediaType::Video;
            offered.audio |= medium.media_line.media_type == SDPMediaType::Audio;
        }
    }
    let remote = response.remote;
    Ok(ClientNegotiatedSession {
        role: SessionRole::WhepPlay,
        offered,
        local_cname: response.local_cname,
        local_ice: response.local_ice,
        local_sdp: response.sdp,
        remote_ufrag: remote.credentials.ufrag,
        remote_pwd: remote.credentials.pwd,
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
