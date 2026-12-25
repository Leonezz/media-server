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
    ClientNegotiatedSession, NegotiatedExtMap, NegotiatedRtx, NegotiatedSession,
    NegotiatedSimulcastLayer, NegotiatedTrack, ServerDescriptionParams, SessionRole,
    WhepClientOfferParams, WhipClientOfferParams, build_local_candidates,
    codec::{OPUS_FMTP, VIDEO_CODECS, default_video_fmtp, whip_audio_codec},
    media::LocalDescription,
    tracks::{collect_tracks_msid_semantic, resolve_outbound_msids},
};
use crate::{
    errors::{WebRtcProtoError, WebRtcProtoResult},
    types::IceMode,
};

struct Offer {
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    extensions: NegotiatedExtMap,
}

impl Offer {
    fn render(
        &self,
        local: &LocalDescription<'_>,
        direction: MediaDirection,
    ) -> WebRtcProtoResult<(String, MsidSemantic)> {
        let mut sections = Vec::new();
        let mut mids = Vec::new();
        if let Some(video) = &self.video {
            mids.push(video.mid.clone());
            let section = if matches!(direction, MediaDirection::RecvOnly) {
                local.video_offer(&video.mid, &self.extensions, video.codec)
            } else {
                local.media(video, direction, &self.extensions, true)
            };
            sections.push(section);
        }
        if let Some(audio) = &self.audio {
            mids.push(audio.mid.clone());
            sections.push(local.media(audio, direction, &self.extensions, sections.is_empty()));
        }
        let semantic = collect_tracks_msid_semantic(self.video.as_ref(), self.audio.as_ref());
        Ok((local.session(mids, sections, &semantic)?, semantic))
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
            trickle,
            cname: format!("yams-cli-{ufrag}"),
            setup: SetupRole::Actpass,
            ice_lite: false,
            rtcp_rsize: true,
        };
        let direction = match role {
            SessionRole::WhipPublish => MediaDirection::SendOnly,
            SessionRole::WhepPlay => MediaDirection::RecvOnly,
        };
        let (local_sdp, msid_semantic) = self.render(&local, direction)?;
        Ok(ClientNegotiatedSession {
            role,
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
        })
    }
}

fn audio_track(
    video: bool,
    codec: RtpAudioCodec,
    msids: Vec<Msid>,
) -> NegotiatedTrack<RtpAudioCodec> {
    NegotiatedTrack {
        mid: if video { "1" } else { "0" }.to_owned(),
        payload_type: codec.default_payload_type(),
        clock_rate: codec.default_clock_rate(),
        ssrc: rand::rng().random_range(100_000..u32::MAX),
        remote_ssrc: None,
        codec,
        fmtp: Some(OPUS_FMTP.to_owned()),
        rtx: None,
        msids,
        rids: Vec::new(),
        simulcast: None,
        simulcast_layers: Vec::new(),
    }
}

fn whep_video_track(codec: RtpVideoCodec, msids: Vec<Msid>) -> NegotiatedTrack<RtpVideoCodec> {
    let ssrc: u32 = rand::rng().random_range(100_000..u32::MAX - 2);
    NegotiatedTrack {
        mid: "0".to_owned(),
        payload_type: codec.default_payload_type(),
        clock_rate: codec.clock_rate(),
        ssrc,
        remote_ssrc: None,
        codec,
        fmtp: default_video_fmtp(codec),
        rtx: Some(NegotiatedRtx {
            payload_type: codec.default_rtx_payload_type(),
            ssrc: ssrc.wrapping_add(1),
            remote_ssrc: None,
            rtx_time_ms: None,
        }),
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
        clock_rate: codec.clock_rate(),
        ssrc: primary_ssrc,
        remote_ssrc: None,
        codec,
        fmtp: params
            .video_fmtp
            .clone()
            .or_else(|| default_video_fmtp(codec)),
        rtx: params.enable_video_rtx.then_some(NegotiatedRtx {
            payload_type: codec.default_rtx_payload_type(),
            ssrc: primary_rtx_ssrc,
            remote_ssrc: None,
            rtx_time_ms: Some(3000),
        }),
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
    let video = params
        .video_codec
        .map(|codec| whip_video_track(&params, codec, &stream_id));
    let audio = audio_codec.map(|codec| {
        audio_track(
            video.is_some(),
            codec,
            vec![Msid::with_track(stream_id, "audio0")],
        )
    });
    let mut extensions = NegotiatedExtMap::offer();
    if video
        .as_ref()
        .is_some_and(|v| !v.simulcast_layers.is_empty())
    {
        extensions.rtp_stream_id = Some(10);
        extensions.repaired_rtp_stream_id = params.enable_video_rtx.then_some(11);
    }
    Offer {
        video,
        audio,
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
    if !params.want_video && !params.want_audio {
        return Err(WebRtcProtoError::Negotiation(
            "WHEP client offer requires want_video or want_audio".into(),
        ));
    }

    let video = params.want_video.then(|| {
        whep_video_track(
            params.preferred_video_codec.unwrap_or(VIDEO_CODECS[0]),
            Vec::new(),
        )
    });
    let audio = params
        .want_audio
        .then(|| audio_track(params.want_video, RtpAudioCodec::Opus, Vec::new()));
    Offer {
        video,
        audio,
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
    if !params.has_video && !params.has_audio {
        return Err(WebRtcProtoError::Negotiation(
            "cannot generate WHEP offer with neither video nor audio".into(),
        ));
    }

    let cname = format!("yams-{}", params.local_ufrag);
    let local_candidates =
        build_local_candidates(params.candidate_ips, params.udp_port, params.tcp_port);

    let video = params.has_video.then(|| {
        let codec = params
            .whep_msid
            .preferred_video_codec
            .and_then(|c| RtpVideoCodec::try_from(c).ok())
            .unwrap_or(VIDEO_CODECS[0]);
        let msids = resolve_outbound_msids(
            &params.whep_msid.video_msids,
            params.whep_msid.default_stream_id.as_deref(),
            &cname,
            "video-0",
        );
        whep_video_track(codec, msids)
    });
    let audio = params.has_audio.then(|| {
        let msids = resolve_outbound_msids(
            &params.whep_msid.audio_msids,
            params.whep_msid.default_stream_id.as_deref(),
            &cname,
            if params.has_video {
                "audio-1"
            } else {
                "audio-0"
            },
        );
        audio_track(params.has_video, RtpAudioCodec::Opus, msids)
    });
    let local = LocalDescription {
        ufrag: params.local_ufrag,
        pwd: params.local_pwd,
        fingerprint: params.cert_fingerprint,
        candidates: &local_candidates,
        cname,
        setup: SetupRole::Actpass,
        trickle: true,
        ice_lite: params.ice_mode == IceMode::Lite,
        rtcp_rsize: true,
    };
    let offer = Offer {
        video,
        audio,
        extensions: NegotiatedExtMap::offer(),
    };
    let (answer_sdp, msid_semantic) = offer.render(&local, MediaDirection::SendOnly)?;
    Ok(NegotiatedSession {
        role: SessionRole::WhepPlay,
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
        answer_sdp,
    })
}
