//! Locally initiated WHIP and WHEP offers.

use rand::Rng;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use sdp_formats::attributes::media_direction::MediaDirection;
use webrtc_formats::sdp_extension::{
    rfc8122::SetupRole,
    rfc8445::Candidate,
    rfc8830::{Msid, MsidSemantic, sanitize_msid_token},
    rfc8851::{Rid, RidDirection},
    rfc8853::{Simulcast, SimulcastStream},
};

use super::{
    ClientNegotiatedSession, NegotiatedAudioFec, NegotiatedDataChannel, NegotiatedExtMap,
    NegotiatedRtx, NegotiatedSession, NegotiatedSimulcastLayer, NegotiatedTrack,
    NegotiatedVideoFec, OfferExtensions, ServerDescriptionParams, SessionRole,
    WhepClientOfferParams, WhipClientOfferParams, build_local_candidates,
    codec::{OPUS_FMTP, VIDEO_CODECS, default_video_fmtp, webrtc_video_codec, whip_audio_codec},
    media::{BundleSection, LocalDescription, ice_attributes},
    tracks::{collect_tracks_msid_semantic, resolve_outbound_msids},
};
use crate::{
    errors::{WebRtcProtoError, WebRtcProtoResult},
    sctp::{DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_SCTP_PORT},
    types::IceMode,
};

struct Offer {
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    video_fec: Option<NegotiatedVideoFec>,
    audio_fec: Option<NegotiatedAudioFec>,
    datachannel: Option<NegotiatedDataChannel>,
    extensions: NegotiatedExtMap,
}

impl Offer {
    fn render(
        &self,
        local: &LocalDescription<'_>,
        direction: MediaDirection,
    ) -> WebRtcProtoResult<(String, super::LocalIce, MsidSemantic)> {
        let mut sections = Vec::new();
        let mut mids = Vec::new();
        if let Some(video) = &self.video {
            mids.push(video.mid.clone());
            let section = if matches!(direction, MediaDirection::RecvOnly) {
                local.video_offer(&video.mid, &self.extensions, video.codec, self.video_fec)
            } else {
                local.media_with_fec(
                    video,
                    direction,
                    &self.extensions,
                    BundleSection::Tagged,
                    self.video_fec,
                    None,
                )
            };
            sections.push(section);
        }
        if let Some(audio) = &self.audio {
            let placement = BundleSection::offer(sections.is_empty());
            mids.push(audio.mid.clone());
            let section = if matches!(direction, MediaDirection::RecvOnly) {
                local.audio_offer(audio, &self.extensions, self.audio_fec, placement)
            } else {
                local.media_with_fec(
                    audio,
                    direction,
                    &self.extensions,
                    placement,
                    None,
                    self.audio_fec,
                )
            };
            sections.push(section);
        }
        if let Some(dc) = &self.datachannel {
            mids.push(dc.mid.clone());
            sections.push(local.datachannel(dc, BundleSection::offer(sections.is_empty())));
        }
        let semantic = collect_tracks_msid_semantic(self.video.as_ref(), self.audio.as_ref());
        let (sdp, ice) = local.session(mids, sections, &semantic)?;
        Ok((sdp, ice, semantic))
    }

    fn client(
        self,
        role: SessionRole,
        ufrag: &str,
        pwd: &str,
        fingerprint: &str,
        candidates: &[Candidate],
        trickle: bool,
    ) -> WebRtcProtoResult<ClientNegotiatedSession> {
        let local = LocalDescription {
            ufrag,
            pwd,
            fingerprint,
            candidates,
            ice: ice_attributes(trickle, IceMode::Full),
            cname: super::local_cname(),
            setup: SetupRole::Actpass,
            rtcp_rsize: true,
        };
        let direction = match role {
            SessionRole::WhipPublish => MediaDirection::SendOnly,
            SessionRole::WhepPlay => MediaDirection::RecvOnly,
        };
        let (local_sdp, local_ice, msid_semantic) = self.render(&local, direction)?;
        Ok(ClientNegotiatedSession {
            role,
            offered: super::MediaKinds {
                video: self.video.is_some(),
                audio: self.audio.is_some(),
            },
            local_cname: local.cname,
            local_ice,
            local_sdp,
            remote_ufrag: String::new(),
            remote_pwd: String::new(),
            remote_fingerprint: None,
            remote_candidates: Vec::new(),
            remote_ice_lite: false,
            dtls_setup: SetupRole::Active,
            transport_cc: self.extensions.transport_wide_cc.is_some(),
            rtcp_rsize: false,
            extmap: self.extensions,
            msid_semantic,
            video: self.video,
            audio: self.audio,
            video_fec: self.video_fec,
            audio_fec: self.audio_fec,
            datachannel: self.datachannel,
        })
    }
}

fn make_extensions(
    has_video: bool,
    has_audio: bool,
    used_ssrcs: &[u32],
    preferred_video_ssrc: Option<u32>,
    ext: OfferExtensions,
) -> (
    Option<NegotiatedVideoFec>,
    Option<NegotiatedAudioFec>,
    Option<NegotiatedDataChannel>,
) {
    let video_fec = if has_video && ext.video_fec {
        let ssrc = super::alloc_distinct_ssrc(
            used_ssrcs,
            preferred_video_ssrc.unwrap_or(100_000).wrapping_add(2),
        );
        Some(NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ssrc,
            remote_ssrc: None,
            repair_window_us: 200_000,
        })
    } else {
        None
    };
    let audio_fec = (has_audio && ext.audio_red).then_some(NegotiatedAudioFec { red_pt: 63 });
    let datachannel = ext.datachannel.then(|| NegotiatedDataChannel {
        mid: (usize::from(has_video) + usize::from(has_audio)).to_string(),
        local_sctp_port: DEFAULT_SCTP_PORT,
        remote_sctp_port: DEFAULT_SCTP_PORT,
        max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
    });
    (video_fec, audio_fec, datachannel)
}

fn audio_track(
    video: bool,
    codec: RtpAudioCodec,
    aac: Option<&super::AacHbrParameters>,
    msids: Vec<Msid>,
    used_ssrcs: &[u32],
) -> WebRtcProtoResult<NegotiatedTrack<RtpAudioCodec>> {
    let (pt, clock_rate, channels, fmtp) = match (codec, aac) {
        (RtpAudioCodec::Mpeg4Generic, Some(plan)) => (
            super::codec::AAC_PT,
            plan.clock_rate(),
            Some(plan.channels()),
            Some(plan.fmtp()),
        ),
        (RtpAudioCodec::Mpeg4Generic, None) => {
            return Err(WebRtcProtoError::UnsupportedWhipAudio(codec.into()));
        }
        (_, Some(_)) => {
            return Err(WebRtcProtoError::Negotiation(
                "AAC parameters require MPEG4-GENERIC audio".into(),
            ));
        }
        (_, None) => (
            codec.default_payload_type(),
            codec.default_clock_rate(),
            codec.rtp_channels(),
            (codec == RtpAudioCodec::Opus).then(|| OPUS_FMTP.to_owned()),
        ),
    };
    let te = super::NegotiatedTelephoneEvent::offer(clock_rate);
    Ok(NegotiatedTrack {
        mid: if video { "1" } else { "0" }.to_owned(),
        payload_type: pt,
        remote_source: None,
        clock_rate,
        channels,
        ssrc: super::alloc_distinct_ssrc(used_ssrcs, rand::rng().random_range(100_000..u32::MAX)),
        remote_ssrc: None,
        codec,
        fmtp,
        rtx: None,
        telephone_event: (pt != te.payload_type).then_some(te),
        msids,
        rids: Vec::new(),
        simulcast: None,
        simulcast_layers: Vec::new(),
    })
}

fn whep_video_track(codec: RtpVideoCodec, msids: Vec<Msid>) -> NegotiatedTrack<RtpVideoCodec> {
    let ssrc: u32 = rand::rng().random_range(100_000..u32::MAX - 2);
    NegotiatedTrack {
        mid: "0".to_owned(),
        payload_type: codec.default_payload_type(),
        remote_source: None,
        clock_rate: codec.clock_rate(),
        channels: None,
        ssrc,
        remote_ssrc: None,
        codec,
        fmtp: default_video_fmtp(codec),
        rtx: Some(NegotiatedRtx {
            payload_type: codec.default_rtx_payload_type(),
            remote_source: None,
            ssrc: ssrc.wrapping_add(1),
            remote_ssrc: None,
            rtx_time_ms: None,
        }),
        telephone_event: None,
        msids,
        rids: Vec::new(),
        simulcast: None,
        simulcast_layers: Vec::new(),
    }
}

fn whip_video_track(
    params: &WhipClientOfferParams<'_>,
    codec: RtpVideoCodec,
    stream_id: &str,
) -> NegotiatedTrack<RtpVideoCodec> {
    let has_simulcast = params.simulcast_layers.len() >= 2;
    let (primary_ssrc, primary_rtx_ssrc, rids, simulcast, sim_layers) = if has_simulcast {
        let mut rids = Vec::with_capacity(params.simulcast_layers.len());
        let mut sc_streams = Vec::with_capacity(params.simulcast_layers.len());
        let mut negotiated_layers = Vec::with_capacity(params.simulcast_layers.len());

        for layer in params.simulcast_layers {
            let mut rid_params = Vec::new();
            if let Some(w) = layer.max_width {
                rid_params.push(format!("max-width={w}"));
            }
            if let Some(h) = layer.max_height {
                rid_params.push(format!("max-height={h}"));
            }
            if let Some(br) = layer.max_br {
                rid_params.push(format!("max-br={br}"));
            }
            let param_str = (!rid_params.is_empty()).then(|| rid_params.join(";"));
            rids.push(Rid::new(layer.rid.clone(), RidDirection::Send, param_str));
            sc_streams.push(SimulcastStream::single(layer.rid.clone(), layer.paused));
            negotiated_layers.push(NegotiatedSimulcastLayer {
                rid: layer.rid.clone(),
                paused: layer.paused,
                max_width: layer.max_width,
                max_height: layer.max_height,
                max_br: layer.max_br,
                ssrc: Some(layer.ssrc),
                rtx_ssrc: if params.enable_video_rtx {
                    layer.rtx_ssrc
                } else {
                    None
                },
                fec_ssrc: None,
            });
        }
        let first = &params.simulcast_layers[0];
        (
            first.ssrc,
            if params.enable_video_rtx {
                first.rtx_ssrc.unwrap_or_else(|| first.ssrc.wrapping_add(1))
            } else {
                0
            },
            rids,
            Some(Simulcast {
                send: sc_streams,
                recv: Vec::new(),
            }),
            negotiated_layers,
        )
    } else {
        let ssrc = params
            .simulcast_layers
            .first()
            .map(|l| l.ssrc)
            .unwrap_or_else(|| rand::rng().random_range(100_000..u32::MAX - 4));
        let rtx_ssrc = params
            .simulcast_layers
            .first()
            .and_then(|l| l.rtx_ssrc)
            .unwrap_or_else(|| ssrc.wrapping_add(1));
        (ssrc, rtx_ssrc, Vec::new(), None, Vec::new())
    };

    NegotiatedTrack {
        mid: "0".to_owned(),
        payload_type: codec.default_payload_type(),
        remote_source: None,
        clock_rate: codec.clock_rate(),
        channels: None,
        ssrc: primary_ssrc,
        remote_ssrc: None,
        codec,
        fmtp: params
            .video_fmtp
            .clone()
            .or_else(|| default_video_fmtp(codec)),
        rtx: params.enable_video_rtx.then_some(NegotiatedRtx {
            payload_type: codec.default_rtx_payload_type(),
            remote_source: None,
            ssrc: primary_rtx_ssrc,
            remote_ssrc: None,
            rtx_time_ms: Some(3000),
        }),
        telephone_event: None,
        msids: vec![Msid::with_track(stream_id, "video0")],
        rids,
        simulcast,
        simulcast_layers: sim_layers,
    }
}

/// Construct a client WHIP Offer SDP (`a=sendonly`, single-layer or RFC 8851/8853 Simulcast).
pub fn build_whip_client_offer(
    params: WhipClientOfferParams<'_>,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    build_whip_client_offer_with_extensions(params, OfferExtensions::default())
}

/// Construct a client WHIP Offer SDP with optional DataChannel (`m=application`) and FEC.
pub fn build_whip_client_offer_with_extensions(
    params: WhipClientOfferParams<'_>,
    ext: OfferExtensions,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    if params.video_codec.is_none() && params.audio_codec.is_none() {
        return Err(WebRtcProtoError::Negotiation(
            "WHIP client offer requires at least one video or audio track".into(),
        ));
    }
    let audio_codec = params
        .audio_codec
        .map(|codec| whip_audio_codec(codec.into()))
        .transpose()?;

    let stream_id = sanitize_msid_token(params.stream_id, "yams-whip");
    let mut video = params
        .video_codec
        .map(|codec| webrtc_video_codec(codec.into()))
        .transpose()?
        .map(|codec| whip_video_track(&params, codec, &stream_id));
    let mut used_ssrcs = Vec::new();
    if let Some(v) = &video {
        used_ssrcs.push(v.ssrc);
        if let Some(rtx) = v.rtx {
            used_ssrcs.push(rtx.ssrc);
        }
        for l in &v.simulcast_layers {
            if let Some(s) = l.ssrc {
                used_ssrcs.push(s);
            }
            if let Some(rs) = l.rtx_ssrc {
                used_ssrcs.push(rs);
            }
        }
    }
    let audio = audio_codec
        .map(|codec| {
            audio_track(
                video.is_some(),
                codec,
                ext.aac,
                vec![Msid::with_track(stream_id, "audio0")],
                &used_ssrcs,
            )
        })
        .transpose()?;
    if let Some(a) = &audio {
        used_ssrcs.push(a.ssrc);
    }
    let mut extensions = NegotiatedExtMap::offer();
    if video
        .as_ref()
        .is_some_and(|v| !v.simulcast_layers.is_empty())
    {
        extensions.rtp_stream_id = Some(10);
        extensions.repaired_rtp_stream_id = params.enable_video_rtx.then_some(11);
    }
    let (video_fec, audio_fec, datachannel) = make_extensions(
        video.is_some(),
        audio.is_some(),
        &used_ssrcs,
        video.as_ref().map(|v| v.ssrc),
        ext,
    );
    let audio_fec = audio_fec.filter(|_| audio_codec == Some(RtpAudioCodec::Opus));
    if let (Some(v), Some(NegotiatedVideoFec::FlexFec { ssrc: base_fec, .. })) =
        (&mut video, video_fec)
        && v.simulcast_layers.len() >= 2
    {
        for (idx, layer) in v.simulcast_layers.iter_mut().enumerate() {
            let fec_ssrc =
                super::alloc_distinct_ssrc(&used_ssrcs, base_fec.wrapping_add(idx as u32));
            used_ssrcs.push(fec_ssrc);
            layer.fec_ssrc = Some(fec_ssrc);
        }
    }
    Offer {
        video,
        audio,
        video_fec,
        audio_fec,
        datachannel,
        extensions,
    }
    .client(
        SessionRole::WhipPublish,
        params.local_ufrag,
        params.local_pwd,
        params.cert_fingerprint,
        params.local_candidates,
        params.enable_trickle,
    )
}

/// Construct a client WHEP Offer SDP (`a=recvonly`) advertising all 5 supported video codecs
/// (`H264`, `H265`, `AV1`, `VP9`, `VP8`) + per-codec RFC 4588 RTX + `Opus`.
pub fn build_whep_client_offer(
    params: WhepClientOfferParams<'_>,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    build_whep_client_offer_with_extensions(params, OfferExtensions::default())
}

/// Construct a client WHEP Offer SDP with optional DataChannel (`m=application`) and FEC.
pub fn build_whep_client_offer_with_extensions(
    params: WhepClientOfferParams<'_>,
    ext: OfferExtensions,
) -> WebRtcProtoResult<ClientNegotiatedSession> {
    if !params.want_video && !params.want_audio {
        return Err(WebRtcProtoError::Negotiation(
            "WHEP client offer requires want_video or want_audio".into(),
        ));
    }

    let video = if params.want_video {
        let preferred = params.preferred_video_codec.unwrap_or(VIDEO_CODECS[0]);
        Some(whep_video_track(
            webrtc_video_codec(preferred.into())?,
            Vec::new(),
        ))
    } else {
        None
    };
    let mut used_ssrcs = Vec::new();
    if let Some(v) = &video {
        used_ssrcs.push(v.ssrc);
        if let Some(rtx) = v.rtx {
            used_ssrcs.push(rtx.ssrc);
        }
    }
    let audio = params
        .want_audio
        .then(|| {
            audio_track(
                params.want_video,
                if ext.aac.is_some() {
                    RtpAudioCodec::Mpeg4Generic
                } else {
                    RtpAudioCodec::Opus
                },
                ext.aac,
                Vec::new(),
                &used_ssrcs,
            )
        })
        .transpose()?;
    if let Some(a) = &audio {
        used_ssrcs.push(a.ssrc);
    }
    let (video_fec, audio_fec, datachannel) = make_extensions(
        video.is_some(),
        audio.is_some(),
        &used_ssrcs,
        video.as_ref().map(|v| v.ssrc),
        ext,
    );
    Offer {
        video,
        audio,
        video_fec,
        audio_fec,
        datachannel,
        extensions: NegotiatedExtMap::offer(),
    }
    .client(
        SessionRole::WhepPlay,
        params.local_ufrag,
        params.local_pwd,
        params.cert_fingerprint,
        params.local_candidates,
        params.enable_trickle,
    )
}

/// Generate a server-initiated WHEP Offer SDP for empty-`POST` requests (`draft-ietf-wish-whep` §4.1).
pub fn generate_whep_offer(
    params: ServerDescriptionParams<'_>,
) -> WebRtcProtoResult<NegotiatedSession> {
    generate_whep_offer_with_extensions(params, OfferExtensions::default())
}

/// Generate a server-initiated WHEP Offer SDP with optional DataChannel and FEC extensions.
pub fn generate_whep_offer_with_extensions(
    params: ServerDescriptionParams<'_>,
    ext: OfferExtensions,
) -> WebRtcProtoResult<NegotiatedSession> {
    if !params.has_video && !params.has_audio {
        return Err(WebRtcProtoError::Negotiation(
            "cannot generate WHEP offer with neither video nor audio".into(),
        ));
    }

    let local_candidates =
        build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);

    let video = if params.has_video {
        let codec = params
            .whep_msid
            .preferred_video_codec
            .map(webrtc_video_codec)
            .transpose()?
            .unwrap_or(VIDEO_CODECS[0]);
        let msids = resolve_outbound_msids(
            &params.whep_msid.video_msids,
            params.whep_msid.default_stream_id.as_deref(),
            params.local_ufrag,
            "video-0",
        );
        Some(whep_video_track(codec, msids))
    } else {
        None
    };
    let mut used_ssrcs = Vec::new();
    if let Some(v) = &video {
        used_ssrcs.push(v.ssrc);
        if let Some(rtx) = v.rtx {
            used_ssrcs.push(rtx.ssrc);
        }
    }
    let audio = params
        .has_audio
        .then(|| {
            let msids = resolve_outbound_msids(
                &params.whep_msid.audio_msids,
                params.whep_msid.default_stream_id.as_deref(),
                params.local_ufrag,
                if params.has_video {
                    "audio-1"
                } else {
                    "audio-0"
                },
            );
            let codec = params
                .whep_msid
                .preferred_audio_codec
                .map(whip_audio_codec)
                .transpose()?
                .unwrap_or(RtpAudioCodec::Opus);
            audio_track(
                params.has_video,
                codec,
                params.whep_msid.aac.as_deref(),
                msids,
                &used_ssrcs,
            )
        })
        .transpose()?;
    if let Some(a) = &audio {
        used_ssrcs.push(a.ssrc);
    }
    let (video_fec, mut audio_fec, datachannel) = make_extensions(
        video.is_some(),
        audio.is_some(),
        &used_ssrcs,
        video.as_ref().map(|v| v.ssrc),
        ext,
    );
    if audio
        .as_ref()
        .is_some_and(|a| a.codec != RtpAudioCodec::Opus)
    {
        audio_fec = None;
    }
    let local = LocalDescription {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: &local_candidates,
        cname: super::local_cname(),
        setup: SetupRole::Actpass,
        ice: ice_attributes(true, params.ice_mode),
        rtcp_rsize: true,
    };
    let offer = Offer {
        video,
        audio,
        video_fec,
        audio_fec,
        datachannel,
        extensions: NegotiatedExtMap::offer(),
    };
    let (answer_sdp, local_ice, msid_semantic) = offer.render(&local, MediaDirection::SendOnly)?;
    Ok(NegotiatedSession {
        role: SessionRole::WhepPlay,
        local_cname: local.cname,
        local_ice,
        remote_ufrag: String::new(),
        remote_pwd: String::new(),
        remote_fingerprint: None,
        remote_candidates: Vec::new(),
        dtls_setup: SetupRole::Passive,
        transport_cc: offer.extensions.transport_wide_cc.is_some(),
        rtcp_rsize: false,
        extmap: offer.extensions,
        msid_semantic,
        video: offer.video,
        audio: offer.audio,
        video_fec: offer.video_fec,
        audio_fec: offer.audio_fec,
        datachannel: offer.datachannel,
        answer_sdp,
    })
}
