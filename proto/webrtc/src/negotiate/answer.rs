//! Validate a remote answer against the offered media before updating the live session.

use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::media_direction::MediaDirection,
    session::{RtpPayload, SDPMediaDescription, SDPMediaProtocol, SDPMediaType, Sdp},
};
use yams_diagnostics::SourceLocation;

use super::{
    ClientNegotiatedSession, NegotiatedAudioFec, NegotiatedDataChannel, NegotiatedExtMap,
    NegotiatedSession, NegotiatedTrack, NegotiatedVideoFec, SessionRole,
    codec::{
        match_audio_codec, match_audio_red, match_first_video_in_media, match_flexfec,
        match_red_ulpfec, match_rtx_for_pt, rtp_payloads,
    },
    media::{direction, has_rtcp_rsize},
    remote::{RemoteKind, RemoteTransport},
    tracks::{
        apply_whip_simulcast_answer, collect_tracks_msid_semantic, extract_fec_fr_ssrc,
        extract_media_msids, extract_media_ssrcs, remote_msid_semantic,
    },
};
use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

struct Answer {
    remote: RemoteTransport,
    extensions: NegotiatedExtMap,
    rtcp_rsize: bool,
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
    video_fec: Option<NegotiatedVideoFec>,
    audio_fec: Option<NegotiatedAudioFec>,
    datachannel: Option<NegotiatedDataChannel>,
}

struct AcceptedMedia<'a, C> {
    offered: &'a NegotiatedTrack<C>,
    media: &'a SDPMediaDescription,
    payloads: Vec<RtpPayload<'a>>,
    index: usize,
    direction: MediaDirection,
}

impl<C> AcceptedMedia<'_, C> {
    // All local offers are unidirectional. RFC 3264 §6.1 requires the
    // opposite direction for each accepted, active answer section.
    fn validate_direction(&self, expected: MediaDirection) -> WebRtcProtoResult<()> {
        if self.direction == expected {
            return Ok(());
        }
        Err(WebRtcProtoError::AnswerDirection {
            media_index: self.index,
            expected,
            actual: self.direction,
            origin: SourceLocation::caller(),
        })
    }
}

fn accepted_media<'a, C>(
    answer: &'a Sdp,
    kind: SDPMediaType,
    offered: Option<&'a NegotiatedTrack<C>>,
) -> WebRtcProtoResult<Option<AcceptedMedia<'a, C>>> {
    let Some(offered) = offered else {
        return Ok(None);
    };
    for (index, media) in answer.media_description.iter().enumerate() {
        if media.media_line.media_type != kind || media.media_line.port.port == 0 {
            continue;
        }
        let direction = direction(answer, media);
        if matches!(direction, MediaDirection::Inactive) {
            continue;
        }
        let mid = super::parse_unique_mid(media, "accepted media section")?.ok_or_else(|| {
            WebRtcProtoError::Negotiation("accepted media section missing a=mid".into())
        })?;
        if mid != offered.mid {
            continue;
        }
        return Ok(Some(AcceptedMedia {
            offered,
            media,
            payloads: rtp_payloads(media, index)?,
            index,
            direction,
        }));
    }
    Ok(None)
}

fn accepted_datachannel(
    answer: &Sdp,
    offered: Option<&NegotiatedDataChannel>,
) -> WebRtcProtoResult<Option<NegotiatedDataChannel>> {
    let Some(offered) = offered else {
        return Ok(None);
    };
    for media in &answer.media_description {
        if media.media_line.media_type != SDPMediaType::Application
            || media.media_line.port.port == 0
            || !matches!(media.media_line.protocol, SDPMediaProtocol::UdpDtlsSctp)
            || !media
                .media_line
                .format
                .iter()
                .any(|f| f == "webrtc-datachannel")
        {
            continue;
        }
        let mid =
            super::parse_unique_mid(media, "accepted datachannel section")?.ok_or_else(|| {
                WebRtcProtoError::Negotiation("accepted datachannel section missing a=mid".into())
            })?;
        if mid != offered.mid {
            continue;
        }
        if !super::bundle_contains_mid(answer, &mid)? {
            continue;
        }
        let (remote_sctp_port, remote_max) = super::parse_datachannel_attrs(
            media,
            offered.remote_sctp_port,
            offered.max_message_size,
        )?;
        return Ok(Some(NegotiatedDataChannel {
            mid: offered.mid.clone(),
            local_sctp_port: offered.local_sctp_port,
            remote_sctp_port,
            max_message_size: super::effective_max_message_size(remote_max),
        }));
    }
    Ok(None)
}

impl Answer {
    #[allow(clippy::too_many_arguments)]
    fn negotiate(
        sdp: &Sdp,
        peer: RemoteKind,
        receiving: bool,
        offered_video: Option<&NegotiatedTrack<RtpVideoCodec>>,
        offered_audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
        offered_video_fec: Option<NegotiatedVideoFec>,
        offered_audio_fec: Option<NegotiatedAudioFec>,
        offered_dc: Option<&NegotiatedDataChannel>,
    ) -> WebRtcProtoResult<Self> {
        let remote = RemoteTransport::read(sdp, peer)?;
        let mut extensions = NegotiatedExtMap::default();
        // Structural payload conflicts take precedence over direction checks.
        let video = accepted_media(sdp, SDPMediaType::Video, offered_video)?;
        let audio = accepted_media(sdp, SDPMediaType::Audio, offered_audio)?;
        let datachannel = accepted_datachannel(sdp, offered_dc)?;
        let expected = if receiving {
            MediaDirection::SendOnly
        } else {
            MediaDirection::RecvOnly
        };
        let mut accepted_count = 0usize;
        let mut all_rtcp_rsize = true;
        let mut any_rtcp_rsize = false;
        let mut video_fec = None;
        let mut audio_fec = None;
        let video = if let Some(video) = video
            && let Some((pt, codec, fmtp)) = match_first_video_in_media(&video.payloads)
            // Only a WHEP client offers a list. Senders already have a packetizer
            // configured for the exact codec and payload they offered.
            && (receiving || (pt == video.offered.payload_type && codec == video.offered.codec))
        {
            video.validate_direction(expected)?;
            let AcceptedMedia {
                offered,
                media,
                payloads,
                ..
            } = video;
            let mut track = offered.clone();
            let (ssrc, rtx_ssrc) = extract_media_ssrcs(media);
            track.remote_ssrc = ssrc;
            if receiving {
                track.msids = extract_media_msids(media, ssrc);
            }
            track.payload_type = pt;
            track.codec = codec;
            track.clock_rate = codec.clock_rate();
            track.fmtp = fmtp;
            track.rtx = offered.rtx.and_then(|mut rtx| {
                let (rtx_pt, time_ms) = match_rtx_for_pt(&payloads, pt, track.clock_rate.into())?;
                rtx.payload_type = rtx_pt;
                rtx.remote_ssrc = rtx_ssrc;
                rtx.rtx_time_ms = time_ms;
                Some(rtx)
            });
            video_fec = match offered_video_fec {
                Some(NegotiatedVideoFec::FlexFec { ssrc: fec_ssrc, .. }) => {
                    match_flexfec(&payloads)?.map(|(payload_type, repair_window_us)| {
                        NegotiatedVideoFec::FlexFec {
                            payload_type,
                            ssrc: fec_ssrc,
                            remote_ssrc: extract_fec_fr_ssrc(media, ssrc),
                            repair_window_us,
                        }
                    })
                }
                Some(NegotiatedVideoFec::RedUlpFec { .. }) => match_red_ulpfec(&payloads)
                    .map(|(red_pt, ulpfec_pt)| NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }),
                None => {
                    if match_flexfec(&payloads)?.is_some() || match_red_ulpfec(&payloads).is_some()
                    {
                        return Err(WebRtcProtoError::Negotiation(
                            "answer negotiated video FEC that was not offered".into(),
                        ));
                    }
                    None
                }
            };
            let video_extensions = NegotiatedExtMap::for_media(sdp, media, pt);
            if !receiving && matches!(peer, RemoteKind::ServerAnswer) {
                apply_whip_simulcast_answer(media, &mut track, &mut video_fec, &video_extensions)?;
            }
            extensions.merge(&video_extensions);
            accepted_count += 1;
            let has_rsize = has_rtcp_rsize(media);
            all_rtcp_rsize &= has_rsize;
            any_rtcp_rsize |= has_rsize;
            Some(track)
        } else {
            None
        };
        let audio = if let Some(audio) = audio
            && let Some((pt, codec, clock_rate, channels, fmtp)) =
                match_audio_codec(audio.media, &audio.payloads, None)
            && (receiving || (audio.offered.codec == codec && audio.offered.payload_type == pt))
        {
            audio.validate_direction(expected)?;
            let AcceptedMedia {
                offered,
                media,
                payloads,
                ..
            } = audio;
            let mut track = offered.clone();
            let (ssrc, _) = extract_media_ssrcs(media);
            track.remote_ssrc = ssrc;
            if receiving {
                track.msids = extract_media_msids(media, ssrc);
            }
            track.codec = codec;
            track.payload_type = pt;
            track.clock_rate = clock_rate;
            track.channels = channels;
            track.telephone_event = super::codec::match_telephone_event(&payloads, pt);
            track.fmtp = fmtp;
            audio_fec = if codec == RtpAudioCodec::Opus {
                match offered_audio_fec {
                    Some(_) => {
                        match_audio_red(&payloads, pt)?.map(|red_pt| NegotiatedAudioFec { red_pt })
                    }
                    None => {
                        if match_audio_red(&payloads, pt)?.is_some() {
                            return Err(WebRtcProtoError::Negotiation(
                                "answer negotiated audio RED that was not offered".into(),
                            ));
                        }
                        None
                    }
                }
            } else {
                None
            };
            extensions.merge(&NegotiatedExtMap::for_media(sdp, media, pt));
            accepted_count += 1;
            let has_rsize = has_rtcp_rsize(media);
            all_rtcp_rsize &= has_rsize;
            any_rtcp_rsize |= has_rsize;
            Some(track)
        } else {
            None
        };

        super::validate_bundle(video.as_ref(), audio.as_ref(), video_fec, audio_fec)?;
        if any_rtcp_rsize && !all_rtcp_rsize {
            return Err(WebRtcProtoError::Negotiation(
                "bundled answer sections must agree on a=rtcp-rsize".into(),
            ));
        }
        if video.is_none() && audio.is_none() {
            return Err(WebRtcProtoError::Negotiation(
                "peer rejected all offered video and audio media tracks".into(),
            ));
        }
        Ok(Self {
            remote,
            extensions,
            rtcp_rsize: accepted_count > 0 && all_rtcp_rsize,
            video,
            audio,
            video_fec,
            audio_fec,
            datachannel,
        })
    }
}

/// Apply the server's `201 Created` SDP Answer to a client-offered WHIP or WHEP session.
pub fn apply_client_offer_answer(
    session: &mut ClientNegotiatedSession,
    server_answer_sdp: &str,
) -> WebRtcProtoResult<()> {
    let sdp = Sdp::reader().read_from(server_answer_sdp)?;
    let receiving = session.role == SessionRole::WhepPlay;
    let Answer {
        remote,
        extensions,
        rtcp_rsize,
        video,
        audio,
        video_fec,
        audio_fec,
        datachannel,
    } = Answer::negotiate(
        &sdp,
        RemoteKind::ServerAnswer,
        receiving,
        session.video.as_ref(),
        session.audio.as_ref(),
        session.video_fec,
        session.audio_fec,
        session.datachannel.as_ref(),
    )?;

    session.msid_semantic = if receiving {
        remote_msid_semantic(&sdp, video.as_ref(), audio.as_ref())
    } else {
        collect_tracks_msid_semantic(video.as_ref(), audio.as_ref())
    };
    session.video = video;
    session.audio = audio;
    session.video_fec = video_fec;
    session.audio_fec = audio_fec;
    session.datachannel = datachannel;
    session.remote_ufrag = remote.ufrag;
    session.remote_pwd = remote.pwd;
    session.remote_fingerprint = remote.fingerprint;
    session.remote_candidates = remote.candidates;
    session.remote_ice_lite = remote.ice_lite;
    session.dtls_setup = remote.local_setup;
    session.transport_cc = extensions.transport_wide_cc.is_some();
    session.rtcp_rsize = rtcp_rsize;
    session.extmap = extensions;
    Ok(())
}

/// Apply a client SDP Answer (`PATCH application/sdp`) to a pending server-offer WHEP session.
pub fn apply_whep_answer(
    session: &mut NegotiatedSession,
    answer_sdp: &str,
) -> WebRtcProtoResult<()> {
    let sdp = Sdp::reader().read_from(answer_sdp)?;
    let Answer {
        remote,
        extensions,
        rtcp_rsize,
        video,
        audio,
        video_fec,
        audio_fec,
        datachannel,
    } = Answer::negotiate(
        &sdp,
        RemoteKind::ClientAnswer,
        false,
        session.video.as_ref(),
        session.audio.as_ref(),
        session.video_fec,
        session.audio_fec,
        session.datachannel.as_ref(),
    )?;

    session.msid_semantic = collect_tracks_msid_semantic(video.as_ref(), audio.as_ref());
    session.video = video;
    session.audio = audio;
    session.video_fec = video_fec;
    session.audio_fec = audio_fec;
    session.datachannel = datachannel;
    session.remote_ufrag = remote.ufrag;
    session.remote_pwd = remote.pwd;
    session.remote_fingerprint = remote.fingerprint;
    session.remote_candidates = remote.candidates;
    session.dtls_setup = remote.local_setup;
    session.transport_cc = extensions.transport_wide_cc.is_some();
    session.rtcp_rsize = rtcp_rsize;
    session.extmap = extensions;
    Ok(())
}
