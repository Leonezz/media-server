//! Validate a remote answer against the offered media before updating the live session.

use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::media_direction::MediaDirection,
    session::{RtpPayload, SDPMediaDescription, SDPMediaProtocol, SDPMediaType, Sdp},
};
use yams_diagnostics::SourceLocation;

use super::{
    ClientNegotiatedSession, NegotiatedAudioFec, NegotiatedDataChannel, NegotiatedExtMap,
    NegotiatedSession, NegotiatedTrack, NegotiatedVideoFec, RemoteRtpSource, SessionRole,
    codec::{
        MatchedCodec, match_audio_codec, match_audio_red, match_first_video_in_media,
        match_flexfec, match_red_ulpfec, match_rtx_for_pt, rtp_payloads,
    },
    media::{direction, has_rtcp_rsize},
    remote::{RemoteKind, RemoteTransport, SelectedTransport},
    tracks::{
        apply_whip_simulcast_answer, collect_tracks_msid_semantic, extract_fec_fr_ssrc,
        extract_media_msids, extract_media_ssrcs, remote_msid_semantic,
    },
};
use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

struct Answer {
    remote: SelectedTransport,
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
    remote: &RemoteTransport,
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
        // An inactive, non-rejected answer tag can carry the common
        // transport. Other inactive sections never participate in ICE.
        let inactive = direction == MediaDirection::Inactive;
        if inactive && !remote.is_bundle_tag(&offered.mid) {
            continue;
        }
        let Some(mid) = super::parse_unique_mid(media, "accepted media section")? else {
            if inactive {
                continue;
            }
            return Err(WebRtcProtoError::Negotiation(
                "accepted media section missing a=mid".into(),
            ));
        };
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

fn accepted_datachannel<'a>(
    answer: &'a Sdp,
    remote: &RemoteTransport,
    offered: Option<&NegotiatedDataChannel>,
) -> WebRtcProtoResult<Option<(NegotiatedDataChannel, &'a SDPMediaDescription)>> {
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
        if !remote.bundle_contains_mid(&mid) {
            continue;
        }
        let (remote_sctp_port, remote_max) = super::parse_datachannel_attrs(
            media,
            offered.remote_sctp_port,
            offered.max_message_size,
        )?;
        return Ok(Some((
            NegotiatedDataChannel {
                mid: offered.mid.clone(),
                local_sctp_port: offered.local_sctp_port,
                remote_sctp_port,
                max_message_size: super::effective_max_message_size(remote_max),
            },
            media,
        )));
    }
    Ok(None)
}

impl Answer {
    #[allow(clippy::too_many_arguments)]
    fn negotiate(
        sdp: &Sdp,
        peer: RemoteKind,
        offered_tag: &str,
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
        let video = accepted_media(sdp, &remote, SDPMediaType::Video, offered_video)?;
        let audio = accepted_media(sdp, &remote, SDPMediaType::Audio, offered_audio)?;
        let datachannel = accepted_datachannel(sdp, &remote, offered_dc)?;
        let expected = if receiving {
            MediaDirection::SendOnly
        } else {
            MediaDirection::RecvOnly
        };
        let mut accepted = Vec::new();
        let mut all_rtcp_rsize = true;
        let mut any_rtcp_rsize = false;
        let mut video_fec = None;
        let mut audio_fec = None;
        let video = if let Some(video) = video
            && let Some(MatchedCodec { pt, codec, fmtp, source, .. }) = match_first_video_in_media(&video.payloads)
            // Only a WHEP client offers a list. Senders already have a packetizer
            // configured for the exact codec and payload they offered.
            && (receiving || (pt == video.offered.payload_type && codec == video.offered.codec))
            && (video.direction != MediaDirection::Inactive || !receiving || codec.default_payload_type() == pt)
        {
            accepted.push((video.offered.mid.as_str(), video.media));
            if video.direction == MediaDirection::Inactive {
                None
            } else {
                video.validate_direction(expected)?;
                let AcceptedMedia {
                    offered,
                    media,
                    payloads,
                    index,
                    ..
                } = video;
                let mut track = offered.clone();
                track.remote_source = Some(RemoteRtpSource {
                    media_index: index,
                    payload: source,
                });
                let (ssrc, rtx_ssrc) = extract_media_ssrcs(media);
                track.remote_ssrc = ssrc;
                if receiving {
                    track.msids = extract_media_msids(media, ssrc);
                }
                track.payload_type = pt;
                track.codec = codec;
                track.clock_rate = codec.clock_rate();
                track.fmtp = fmtp;
                track.rtx = offered.rtx.and_then(|rtx| {
                    let matched = match_rtx_for_pt(&payloads, pt, track.clock_rate.into())?;
                    Some(matched.bind(rtx.ssrc, rtx_ssrc))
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
                    Some(NegotiatedVideoFec::RedUlpFec { .. }) => {
                        match_red_ulpfec(&payloads).map(|(red_pt, ulpfec_pt)| {
                            NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }
                        })
                    }
                    None => {
                        if match_flexfec(&payloads)?.is_some()
                            || match_red_ulpfec(&payloads).is_some()
                        {
                            return Err(WebRtcProtoError::Negotiation(
                                "answer negotiated video FEC that was not offered".into(),
                            ));
                        }
                        None
                    }
                };
                let video_extensions = NegotiatedExtMap::for_media(sdp, media, pt, expected);
                if !receiving && matches!(peer, RemoteKind::ServerAnswer) {
                    apply_whip_simulcast_answer(
                        media,
                        &mut track,
                        &mut video_fec,
                        &video_extensions,
                    )?;
                }
                extensions.merge(&video_extensions);
                let has_rsize = has_rtcp_rsize(media);
                all_rtcp_rsize &= has_rsize;
                any_rtcp_rsize |= has_rsize;
                Some(track)
            }
        } else {
            None
        };
        let audio = if let Some(audio) = audio
            && let Some(MatchedCodec {
                pt,
                codec,
                clock_rate,
                channels,
                fmtp,
                source,
            }) = match_audio_codec(audio.media, &audio.payloads, None)
            && (receiving
                || (audio.offered.codec == codec && audio.offered.payload_type == pt)
                || codec == RtpAudioCodec::Mpeg4Generic)
        {
            let offered = audio.offered;
            let allowed = if codec == RtpAudioCodec::Mpeg4Generic {
                offered.codec == codec
                    && offered.payload_type == pt
                    && offered.clock_rate == clock_rate
                    && offered.channels == channels
                    && offered.fmtp == fmtp
            } else if receiving {
                super::codec::AUDIO_CODECS.contains(&codec) && codec.default_payload_type() == pt
            } else {
                offered.codec == codec && offered.payload_type == pt
            };
            if !allowed {
                return Err(WebRtcProtoError::Negotiation(
                    "answer changed the offered audio payload".into(),
                ));
            }
            accepted.push((offered.mid.as_str(), audio.media));
            if audio.direction == MediaDirection::Inactive {
                None
            } else {
                audio.validate_direction(expected)?;
                let AcceptedMedia {
                    offered,
                    media,
                    payloads,
                    index,
                    ..
                } = audio;
                let mut track = offered.clone();
                track.remote_source = Some(RemoteRtpSource {
                    media_index: index,
                    payload: source,
                });
                let (ssrc, _) = extract_media_ssrcs(media);
                track.remote_ssrc = ssrc;
                if receiving {
                    track.msids = extract_media_msids(media, ssrc);
                }
                track.codec = codec;
                track.payload_type = pt;
                track.clock_rate = clock_rate;
                track.channels = channels;
                track.telephone_event =
                    super::codec::match_telephone_event(&payloads, pt, clock_rate);
                if let Some(te) = &track.telephone_event {
                    let offered_pt = if receiving {
                        // The WHEP receive offer lists events for every advertised clock.
                        Some(super::NegotiatedTelephoneEvent::local_payload_type(
                            clock_rate,
                        ))
                    } else {
                        offered
                            .telephone_event
                            .as_ref()
                            .map(|event| event.payload_type)
                    };
                    if offered_pt != Some(te.payload_type) {
                        return Err(WebRtcProtoError::Negotiation(
                            "answer changed the offered telephone-event payload".into(),
                        ));
                    }
                }
                track.fmtp = fmtp;
                audio_fec = if codec == RtpAudioCodec::Opus {
                    match offered_audio_fec {
                        Some(_) => match_audio_red(&payloads, pt)?
                            .map(|red_pt| NegotiatedAudioFec { red_pt }),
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
                extensions.merge(&NegotiatedExtMap::for_media(sdp, media, pt, expected));
                let has_rsize = has_rtcp_rsize(media);
                all_rtcp_rsize &= has_rsize;
                any_rtcp_rsize |= has_rsize;
                Some(track)
            }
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
        if !video
            .as_ref()
            .is_some_and(|t| remote.bundle_contains_mid(&t.mid))
            && !audio
                .as_ref()
                .is_some_and(|t| remote.bundle_contains_mid(&t.mid))
        {
            return Err(WebRtcProtoError::Negotiation(
                "answer has no active media in the BUNDLE group".into(),
            ));
        }
        if let Some((dc, media)) = &datachannel {
            accepted.push((dc.mid.as_str(), *media));
        }
        let remote = remote.select_transport(sdp, accepted.iter().copied())?;
        // RFC 9143 §§7.3.1 and 7.4. Our local offer has only one
        // nonzero transport. An answer cannot promote a bundle-only MID.
        if remote.bundle_tag != offered_tag {
            return Err(WebRtcProtoError::Negotiation(
                "answer selected a transport absent from the local offer".into(),
            ));
        }
        Ok(Self {
            remote,
            extensions,
            rtcp_rsize: all_rtcp_rsize,
            video,
            audio,
            video_fec,
            audio_fec,
            datachannel: datachannel.map(|(dc, _)| dc),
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
        &session.local_ice.bundle_tag,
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
    session.remote_ufrag = remote.credentials.ufrag;
    session.remote_pwd = remote.credentials.pwd;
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
        &session.local_ice.bundle_tag,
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
    session.remote_ufrag = remote.credentials.ufrag;
    session.remote_pwd = remote.credentials.pwd;
    session.remote_fingerprint = remote.fingerprint;
    session.remote_candidates = remote.candidates;
    session.dtls_setup = remote.local_setup;
    session.transport_cc = extensions.transport_wide_cc.is_some();
    session.rtcp_rsize = rtcp_rsize;
    session.extmap = extensions;
    Ok(())
}
