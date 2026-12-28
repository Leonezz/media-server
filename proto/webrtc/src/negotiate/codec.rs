//! RTP payload matching and codec preferences used by both offerers and answerers.

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use iana_formats::media_types::{SUBTYPE_FLEXFEC, SUBTYPE_RED, SUBTYPE_RTX, SUBTYPE_ULPFEC};
use rtp_formats::{
    codec::{flexfec::FlexFecFmtp, red::RedFmtp, rtx::RtxFmtp},
    payload_types::{RtpAudioCodec, RtpVideoCodec},
};
use sdp_formats::session::{RtpPayload, SDPMediaDescription, SDPMediaType};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

pub(super) const VIDEO_CODECS: [RtpVideoCodec; 5] = [
    RtpVideoCodec::H264,
    RtpVideoCodec::H265,
    RtpVideoCodec::Av1,
    RtpVideoCodec::Vp9,
    RtpVideoCodec::Vp8,
];
pub(super) const OPUS_FMTP: &str = "minptime=10;useinbandfec=1";

/// RTP transport support alone does not establish WebRTC negotiation support.
pub fn webrtc_video_codec(codec: VideoCodecCommon) -> WebRtcProtoResult<RtpVideoCodec> {
    RtpVideoCodec::try_from(codec)
        .ok()
        .filter(|candidate| VIDEO_CODECS.contains(candidate))
        .ok_or(WebRtcProtoError::UnsupportedVideo(codec))
}

/// WebRTC audio codecs negotiated directly without forced transcoding.
pub fn is_webrtc_audio_codec(codec: AudioCodecCommon) -> bool {
    matches!(
        codec,
        AudioCodecCommon::OPUS
            | AudioCodecCommon::G711MULawLogarithmicPCM
            | AudioCodecCommon::G711ALawLogarithmicPCM
            | AudioCodecCommon::G722
    )
}

pub(super) const AUDIO_CODECS: [RtpAudioCodec; 4] = [
    RtpAudioCodec::Opus,
    RtpAudioCodec::Pcmu,
    RtpAudioCodec::Pcma,
    RtpAudioCodec::G722,
];

/// WHIP offers and the publisher share the supported WebRTC audio profile.
/// Other RTP codecs (e.g. MP3/AC-3/AAC) can be used by RTSP without being valid WHIP inputs.
pub fn whip_audio_codec(codec: AudioCodecCommon) -> WebRtcProtoResult<RtpAudioCodec> {
    if !is_webrtc_audio_codec(codec) {
        return Err(WebRtcProtoError::UnsupportedWhipAudio(codec));
    }
    RtpAudioCodec::try_from(codec).map_err(|_| WebRtcProtoError::UnsupportedWhipAudio(codec))
}

/// Called after considering all the alternatives on an active WHIP m-line.
pub(super) fn unsupported_whip_audio(
    media: &SDPMediaDescription,
    payloads: &[RtpPayload<'_>],
) -> Option<AudioCodecCommon> {
    for payload in payloads {
        if let Ok(codec) = payload.map.encoding_name.parse::<RtpAudioCodec>()
            && !matches!(
                codec,
                RtpAudioCodec::Opus
                    | RtpAudioCodec::Pcmu
                    | RtpAudioCodec::Pcma
                    | RtpAudioCodec::G722
            )
        {
            return Some(codec.into());
        }
    }
    // Static PT 14 can be present without an rtpmap.
    let mpa = RtpAudioCodec::Mpa.default_payload_type();
    (media
        .media_line
        .format
        .iter()
        .any(|pt| pt.parse::<u8>() == Ok(mpa))
        && !payloads.iter().any(|p| p.map.payload_type == mpa))
    .then_some(AudioCodecCommon::MP3)
}

pub(super) fn default_video_fmtp(codec: RtpVideoCodec) -> Option<String> {
    match codec {
        RtpVideoCodec::H264 => Some(
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
        ),
        RtpVideoCodec::H265 | RtpVideoCodec::H266 | RtpVideoCodec::Vp8 => None,
        RtpVideoCodec::Vp9 => Some("profile-id=0".to_owned()),
        RtpVideoCodec::Av1 => Some("level-idx=8;profile=0;tier=0".to_owned()),
    }
}

/// Validate each active m= section once before selecting primary and RTX
/// payloads. Ambiguous declarations are distinct from unsupported codecs.
#[track_caller]
pub(super) fn rtp_payloads(
    media: &SDPMediaDescription,
    media_index: usize,
) -> WebRtcProtoResult<Vec<RtpPayload<'_>>> {
    media.rtp_payloads().ctx(WebRtcProtoError::Payloads, |e| {
        let kind = match media.media_line.media_type {
            SDPMediaType::Video => "video",
            SDPMediaType::Audio => "audio",
            _ => "other",
        };
        frame!("webrtc.rtp_payloads", media_index, kind).with_reason(e.diagnostic())
    })
}

fn video_candidate(candidate: &RtpPayload<'_>) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    let map = candidate.map;
    let codec = map.encoding_name.parse::<RtpVideoCodec>().ok()?;
    if !VIDEO_CODECS.contains(&codec)
        || map.clock_rate != u64::from(codec.clock_rate())
        || map.encoding_params.is_some()
    {
        return None;
    }
    let params = candidate.fmtp.map(|f| f.params.clone());
    if codec == RtpVideoCodec::H264
        && let Some(fmtp) = params.as_deref()
    {
        let mut modes = fmtp.split(';').filter_map(|kv| {
            let (name, value) = kv.trim().split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case("packetization-mode")
                .then_some(value.trim())
        });
        if modes.next().is_some_and(|v| !matches!(v, "0" | "1")) || modes.next().is_some() {
            return None;
        }
    }
    Some((map.payload_type, codec, params))
}

pub(super) fn match_first_video_in_media(
    payloads: &[RtpPayload<'_>],
) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    payloads.iter().find_map(video_candidate)
}

/// When sending a known source use that codec. Otherwise prefer supported
/// codecs in server order and retain the first equally ranked payload.
pub(super) fn match_video_codec(
    payloads: &[RtpPayload<'_>],
    preferred: Option<VideoCodecCommon>,
) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    let preferred = preferred.map(webrtc_video_codec).transpose().ok()?;
    payloads
        .iter()
        .filter_map(video_candidate)
        .filter(|(_, codec, _)| preferred.is_none_or(|wanted| wanted == *codec))
        .min_by_key(|(_, codec, fmtp)| {
            let fmtp = fmtp.as_deref().unwrap_or_default();
            let profile_rank = match codec {
                RtpVideoCodec::H264 if !fmtp.contains("packetization-mode=1") => 2,
                RtpVideoCodec::H264 if !(fmtp.contains("42e0") || fmtp.contains("42001f")) => 1,
                RtpVideoCodec::Vp9
                    if fmtp.contains("profile-id=") && !fmtp.contains("profile-id=0") =>
                {
                    1
                }
                _ => 0,
            };
            (VIDEO_CODECS.iter().position(|c| c == codec), profile_rank)
        })
}

pub(super) type MatchedAudioCodec = (u8, RtpAudioCodec, u32, Option<u8>, Option<String>);

pub(super) fn match_audio_codec(
    media: &SDPMediaDescription,
    payloads: &[RtpPayload<'_>],
    preferred: Option<AudioCodecCommon>,
) -> Option<MatchedAudioCodec> {
    let preferred = preferred.and_then(|c| RtpAudioCodec::try_from(c).ok());
    let mut candidates: Vec<MatchedAudioCodec> = Vec::new();
    for candidate in payloads {
        let map = candidate.map;
        let Ok(codec) = map.encoding_name.parse::<RtpAudioCodec>() else {
            continue;
        };
        let valid = match codec {
            RtpAudioCodec::Opus => map.clock_rate == 48_000 && map.encoding_params == Some(2),
            RtpAudioCodec::Pcmu | RtpAudioCodec::Pcma => {
                (8_000..=48_000).contains(&map.clock_rate)
                    && map.encoding_params.is_none_or(|n| (1..=2).contains(&n))
            }
            RtpAudioCodec::G722 => {
                map.clock_rate == 8_000 && map.encoding_params.is_none_or(|n| n == 1)
            }
            _ => false,
        };
        if valid {
            candidates.push((
                map.payload_type,
                codec,
                map.clock_rate as u32,
                map.encoding_params.and_then(|n| u8::try_from(n).ok()),
                candidate.fmtp.map(|f| f.params.clone()),
            ));
        }
    }
    // RFC 3551 static audio payload types (PCMU=0, PCMA=8, G722=9) may omit a=rtpmap.
    for fmt in &media.media_line.format {
        let Ok(pt) = fmt.parse::<u8>() else { continue };
        if payloads.iter().any(|p| p.map.payload_type == pt) {
            continue;
        }
        let codec = match pt {
            0 => RtpAudioCodec::Pcmu,
            8 => RtpAudioCodec::Pcma,
            9 => RtpAudioCodec::G722,
            _ => continue,
        };
        candidates.push((
            pt,
            codec,
            codec.default_clock_rate(),
            codec.rtp_channels(),
            None,
        ));
    }
    candidates
        .into_iter()
        .filter(|(_, codec, _, _, _)| preferred.is_none_or(|wanted| wanted == *codec))
        .min_by_key(|(_, codec, _, _, _)| AUDIO_CODECS.iter().position(|c| c == codec))
}

pub(super) fn match_telephone_event(
    payloads: &[RtpPayload<'_>],
    primary_pt: u8,
) -> Option<super::NegotiatedTelephoneEvent> {
    payloads.iter().find_map(|candidate| {
        let map = candidate.map;
        if map.payload_type == primary_pt
            || !map
                .encoding_name
                .eq_ignore_ascii_case(iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT)
        {
            return None;
        }
        if map.payload_type > 127 || map.clock_rate == 0 || map.clock_rate > u64::from(u32::MAX) {
            return None;
        }
        if let Some(fmtp) = candidate.fmtp
            && <rtp_formats::codec::telephone_event::TelephoneEventFmtp as wire_codec::TextInspect>::parse_text(&fmtp.params)
                .is_err()
        {
            return None;
        }
        Some(super::NegotiatedTelephoneEvent {
            payload_type: map.payload_type,
            clock_rate: map.clock_rate as u32,
        })
    })
}

pub(super) fn match_rtx_for_pt(
    payloads: &[RtpPayload<'_>],
    primary_pt: u8,
    clock_rate: u64,
) -> Option<(u8, Option<u32>)> {
    if !payloads.iter().any(|p| {
        p.map.payload_type == primary_pt
            && p.map.clock_rate == clock_rate
            && !p.map.encoding_name.eq_ignore_ascii_case(SUBTYPE_RTX)
    }) {
        return None;
    }
    payloads.iter().find_map(|candidate| {
        let map = candidate.map;
        if !map.encoding_name.eq_ignore_ascii_case(SUBTYPE_RTX) || map.clock_rate != clock_rate {
            return None;
        }
        // RTX is optional. An invalid association only removes this candidate;
        // a later RTX entry may still describe the selected primary payload.
        let Ok(params) = candidate.fmtp?.params.parse::<RtxFmtp>() else {
            return None;
        };
        (params.apt == primary_pt).then_some((map.payload_type, params.rtx_time))
    })
}

pub(super) fn match_red_ulpfec(payloads: &[RtpPayload<'_>]) -> Option<(u8, u8)> {
    let red_pt = payloads.iter().find_map(|candidate| {
        let map = candidate.map;
        (map.encoding_name.eq_ignore_ascii_case(SUBTYPE_RED)
            && map.clock_rate == 90_000
            && map.encoding_params.is_none())
        .then_some(map.payload_type)
    })?;
    let ulpfec_pt = payloads.iter().find_map(|candidate| {
        let map = candidate.map;
        (map.encoding_name.eq_ignore_ascii_case(SUBTYPE_ULPFEC)
            && map.clock_rate == 90_000
            && map.encoding_params.is_none())
        .then_some(map.payload_type)
    })?;
    Some((red_pt, ulpfec_pt))
}

pub(super) fn match_flexfec(
    payloads: &[RtpPayload<'_>],
) -> crate::errors::WebRtcProtoResult<Option<(u8, u64)>> {
    for candidate in payloads {
        let map = candidate.map;
        if !map.encoding_name.eq_ignore_ascii_case(SUBTYPE_FLEXFEC)
            || map.clock_rate != 90_000
            || map.encoding_params.is_some()
        {
            continue;
        }
        let repair_window_us = match candidate.fmtp {
            Some(f) => f.params.parse::<FlexFecFmtp>()?.repair_window_us,
            None => 200_000,
        };
        return Ok(Some((map.payload_type, repair_window_us)));
    }
    Ok(None)
}

pub(super) fn match_audio_red(
    payloads: &[RtpPayload<'_>],
    opus_pt: u8,
) -> crate::errors::WebRtcProtoResult<Option<u8>> {
    for candidate in payloads {
        let map = candidate.map;
        if !map.encoding_name.eq_ignore_ascii_case(SUBTYPE_RED)
            || map.clock_rate != 48_000
            || map.encoding_params != Some(2)
        {
            continue;
        }
        let Some(fmtp) = candidate.fmtp else {
            continue;
        };
        let params = fmtp.params.parse::<RedFmtp>()?;
        if !params.encodings.is_empty() && params.encodings.iter().all(|&pt| pt == opus_pt) {
            return Ok(Some(map.payload_type));
        }
    }
    Ok(None)
}
