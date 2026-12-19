//! Validate a remote answer against the offered media before updating the live session.

use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use sdp_formats::{
    attributes::extension::SdpAttributeExtension,
    session::{RtpPayload, SDPMediaDescription, SDPMediaType, Sdp},
};
use webrtc_formats::sdp_extension::rfc8843::Mid;

use super::{
    ClientNegotiatedSession, NegotiatedExtMap, NegotiatedSession, NegotiatedTrack, SessionRole,
    codec::{match_first_video_in_media, match_opus, match_rtx_for_pt, rtp_payloads},
    media::is_inactive,
    remote::{RemoteKind, RemoteTransport},
    tracks::{
        collect_tracks_msid_semantic, extract_media_msids, extract_media_ssrcs,
        remote_msid_semantic,
    },
};
use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

struct Answer {
    remote: RemoteTransport,
    extensions: NegotiatedExtMap,
    video: Option<NegotiatedTrack<RtpVideoCodec>>,
    audio: Option<NegotiatedTrack<RtpAudioCodec>>,
}

struct AcceptedMedia<'a, C> {
    offered: &'a NegotiatedTrack<C>,
    media: &'a SDPMediaDescription,
    payloads: Vec<RtpPayload<'a>>,
}

fn accepted_media<'a, C>(
    answer: &'a Sdp,
    kind: SDPMediaType,
    offered: Option<&'a NegotiatedTrack<C>>,
) -> WebRtcProtoResult<Option<AcceptedMedia<'a, C>>> {
    let Some(offered) = offered else {
        return Ok(None);
    };
    let Some((index, media)) = answer
        .media_description
        .iter()
        .enumerate()
        .find(|(_, media)| {
            media.media_line.media_type == kind
                && media.media_line.port.port != 0
                && !is_inactive(answer, media)
                && media
                    .attributes
                    .iter()
                    .find_map(|a| Mid::try_from_attr(a).ok())
                    .is_none_or(|answer_mid| answer_mid.0 == offered.mid)
        })
    else {
        return Ok(None);
    };
    Ok(Some(AcceptedMedia {
        offered,
        media,
        payloads: rtp_payloads(media, index)?,
    }))
}

impl Answer {
    fn negotiate(
        sdp: &Sdp,
        peer: RemoteKind,
        receiving: bool,
        offered_video: Option<&NegotiatedTrack<RtpVideoCodec>>,
        offered_audio: Option<&NegotiatedTrack<RtpAudioCodec>>,
    ) -> WebRtcProtoResult<Self> {
        let remote = RemoteTransport::read(sdp, peer)?;
        let mut extensions = NegotiatedExtMap::default();
        let video = accepted_media(sdp, SDPMediaType::Video, offered_video)?.and_then(|accepted| {
            let AcceptedMedia {
                offered,
                media,
                payloads,
            } = accepted;
            let (pt, codec, fmtp) = match_first_video_in_media(&payloads)?;
            // Only a WHEP client offers a list of codecs. Senders already have
            // a packetizer configured for the exact codec and payload they offered.
            if !receiving && (pt != offered.payload_type || codec != offered.codec) {
                return None;
            }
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
            extensions.merge(&NegotiatedExtMap::for_media(sdp, media, pt));
            Some(track)
        });
        let audio = accepted_media(sdp, SDPMediaType::Audio, offered_audio)?.and_then(|accepted| {
            let AcceptedMedia {
                offered,
                media,
                payloads,
            } = accepted;
            let (pt, fmtp) = match_opus(&payloads)?;
            if offered.codec != RtpAudioCodec::Opus || offered.payload_type != pt {
                return None;
            }
            let mut track = offered.clone();
            let (ssrc, _) = extract_media_ssrcs(media);
            track.remote_ssrc = ssrc;
            if receiving {
                track.msids = extract_media_msids(media, ssrc);
            }
            track.fmtp = fmtp;
            extensions.merge(&NegotiatedExtMap::for_media(sdp, media, pt));
            Some(track)
        });

        super::validate_bundle(video.as_ref(), audio.as_ref())?;
        if video.is_none() && audio.is_none() {
            return Err(WebRtcProtoError::Negotiation(
                "peer rejected all offered video and audio media tracks".into(),
            ));
        }
        Ok(Self {
            remote,
            extensions,
            video,
            audio,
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
        video,
        audio,
    } = Answer::negotiate(
        &sdp,
        RemoteKind::ServerAnswer,
        receiving,
        session.video.as_ref(),
        session.audio.as_ref(),
    )?;

    session.msid_semantic = if receiving {
        remote_msid_semantic(&sdp, video.as_ref(), audio.as_ref())
    } else {
        collect_tracks_msid_semantic(video.as_ref(), audio.as_ref())
    };
    session.video = video;
    session.audio = audio;
    session.remote_ufrag = remote.ufrag;
    session.remote_pwd = remote.pwd;
    session.remote_fingerprint = remote.fingerprint;
    session.remote_candidates = remote.candidates;
    session.remote_ice_lite = remote.ice_lite;
    session.dtls_setup = remote.local_setup;
    session.transport_cc = extensions.transport_wide_cc.is_some();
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
        video,
        audio,
    } = Answer::negotiate(
        &sdp,
        RemoteKind::ClientAnswer,
        false,
        session.video.as_ref(),
        session.audio.as_ref(),
    )?;

    session.msid_semantic = collect_tracks_msid_semantic(video.as_ref(), audio.as_ref());
    session.video = video;
    session.audio = audio;
    session.remote_ufrag = remote.ufrag;
    session.remote_pwd = remote.pwd;
    session.remote_fingerprint = remote.fingerprint;
    session.remote_candidates = remote.candidates;
    session.dtls_setup = remote.local_setup;
    session.transport_cc = extensions.transport_wide_cc.is_some();
    session.extmap = extensions;
    Ok(())
}
