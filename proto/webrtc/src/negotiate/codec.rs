//! RTP payload matching and codec preferences used by both offerers and answerers.

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use iana_formats::media_types::{SUBTYPE_FLEXFEC, SUBTYPE_RED, SUBTYPE_RTX, SUBTYPE_ULPFEC};
use rtp_formats::{
    codec::{
        flexfec::FlexFecFmtp, red::RedFmtp, rtx::RtxFmtp, telephone_event::TelephoneEventFmtp,
    },
    payload_types::{
        RtpAudioCodec, RtpVideoCodec,
        rtp_payload_type::{G722_AUDIO, PCMA_AUDIO, PCMU_AUDIO},
    },
};
use sdp_formats::session::{
    RtpMapSource, RtpPayload, RtpPayloadSource, SDPMediaDescription, SDPMediaType,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{NegotiatedRtx, RemoteRtxSource};
use crate::errors::{WebRtcProtoError, WebRtcProtoResult};

pub(super) const VIDEO_CODECS: [RtpVideoCodec; 5] = [
    RtpVideoCodec::H264,
    RtpVideoCodec::H265,
    RtpVideoCodec::Av1,
    RtpVideoCodec::Vp9,
    RtpVideoCodec::Vp8,
];
pub(super) const OPUS_FMTP: &str = "minptime=10;useinbandfec=1";
/// PT 97 (the generic RTP default) is already reserved for bundled H.264 RTX.
pub(super) const AAC_PT: u8 = 110;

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
            | AudioCodecCommon::AAC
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
/// AAC additionally requires an explicit ASC-derived plan when creating the offer.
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
    let mut payloads = media.rtp_payloads().ctx(WebRtcProtoError::Payloads, |e| {
        let kind = match media.media_line.media_type {
            SDPMediaType::Video => "video",
            SDPMediaType::Audio => "audio",
            _ => "other",
        };
        frame!("webrtc.rtp_payloads", media_index, kind).with_reason(e.diagnostic())
    })?;
    // The WebRTC peer always demultiplexes RTP and RTCP on the same transport.
    // Check declarations first, then skip ambiguous PTs (RFC 5761 §4) before
    // ranking either media or repair candidates, preserving usable alternatives.
    payloads
        .retain(|p| iana_formats::rtp_parameters::is_rfc5761_mux_payload_type(p.map.payload_type));
    Ok(payloads)
}

/// Keep the provenance beside the candidate throughout ranking. The SDP
/// parameters may be normalized (notably AAC) before they reach a receiver.
pub(super) struct MatchedCodec<C> {
    pub pt: u8,
    pub codec: C,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    pub fmtp: Option<String>,
    pub source: RtpPayloadSource,
}

fn video_candidate(candidate: &RtpPayload<'_>) -> Option<MatchedCodec<RtpVideoCodec>> {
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
    Some(MatchedCodec {
        pt: map.payload_type,
        codec,
        clock_rate: codec.clock_rate(),
        channels: None,
        fmtp: params,
        source: candidate.source,
    })
}

pub(super) fn match_first_video_in_media(
    payloads: &[RtpPayload<'_>],
) -> Option<MatchedCodec<RtpVideoCodec>> {
    payloads.iter().find_map(video_candidate)
}

/// When sending a known source use that codec. Otherwise prefer supported
/// codecs in server order and retain the first equally ranked payload.
pub(super) fn match_video_codec(
    payloads: &[RtpPayload<'_>],
    preferred: Option<VideoCodecCommon>,
) -> Option<MatchedCodec<RtpVideoCodec>> {
    let preferred = preferred.map(webrtc_video_codec).transpose().ok()?;
    payloads
        .iter()
        .filter_map(video_candidate)
        .filter(|candidate| preferred.is_none_or(|wanted| wanted == candidate.codec))
        .min_by_key(|MatchedCodec { codec, fmtp, .. }| {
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

pub(super) fn match_audio_codec(
    media: &SDPMediaDescription,
    payloads: &[RtpPayload<'_>],
    source: Option<&super::WhepMsidConfig>,
) -> Option<MatchedCodec<RtpAudioCodec>> {
    let preferred = source
        .and_then(|s| s.preferred_audio_codec)
        .map(RtpAudioCodec::try_from)
        .transpose()
        .ok()?;
    let explicit = payloads.iter().filter_map(|candidate| {
        let map = candidate.map;
        let codec = map.encoding_name.parse::<RtpAudioCodec>().ok()?;
        if codec == RtpAudioCodec::Mpeg4Generic {
            let aac = super::AacHbrParameters::from_sdp(map, candidate.fmtp?).ok()?;
            return source
                .is_none_or(|s| s.aac.as_deref() == Some(&aac))
                .then(|| MatchedCodec {
                    pt: map.payload_type,
                    codec,
                    clock_rate: aac.clock_rate(),
                    channels: Some(aac.channels()),
                    fmtp: Some(aac.fmtp()),
                    source: candidate.source,
                });
        }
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
        valid.then(|| MatchedCodec {
            pt: map.payload_type,
            codec,
            clock_rate: map.clock_rate as u32,
            channels: map.encoding_params.and_then(|n| u8::try_from(n).ok()),
            fmtp: candidate.fmtp.map(|f| f.params.clone()),
            source: candidate.source,
        })
    });
    // Keep the existing preference for explicit offers at equal codec rank.
    // RFC 3551 static audio payloads may omit a=rtpmap. The static branch
    // uses only the m= format and codec defaults, not a remote fmtp.
    let implicit = media
        .media_line
        .format
        .iter()
        .enumerate()
        .filter_map(|(format_index, fmt)| {
            let pt = fmt.parse::<u8>().ok()?;
            if payloads.iter().any(|p| p.map.payload_type == pt) {
                return None;
            }
            let codec = match pt {
                PCMU_AUDIO => RtpAudioCodec::Pcmu,
                PCMA_AUDIO => RtpAudioCodec::Pcma,
                G722_AUDIO => RtpAudioCodec::G722,
                _ => return None,
            };
            Some(MatchedCodec {
                pt,
                codec,
                clock_rate: codec.default_clock_rate(),
                channels: codec.rtp_channels(),
                fmtp: None,
                source: RtpPayloadSource {
                    format_index,
                    rtpmap: RtpMapSource::Static,
                    fmtp_index: None,
                },
            })
        });
    explicit
        .chain(implicit)
        .filter(|candidate| preferred.is_none_or(|wanted| wanted == candidate.codec))
        .min_by_key(|candidate| {
            AUDIO_CODECS
                .iter()
                .position(|c| *c == candidate.codec)
                .unwrap_or(AUDIO_CODECS.len())
        })
}

impl super::NegotiatedTelephoneEvent {
    /// Distinct dynamic PTs for every clock in a multi-codec WHEP offer.
    /// PCMU, PCMA and G.722 use the 8 kHz clock. Only the explicitly
    /// configured MPEG4-GENERIC payload can add a third clock.
    pub(super) fn local_payload_type(clock_rate: u32) -> u8 {
        const OPUS_EVENTS: u8 = 125;
        const OTHER_AAC_EVENTS: u8 = 124;
        match clock_rate {
            8_000 => rtp_formats::payload_types::rtp_payload_type::TELEPHONE_EVENT_AUDIO,
            48_000 => OPUS_EVENTS,
            _ => OTHER_AAC_EVENTS,
        }
    }

    pub(super) fn offer(clock_rate: u32) -> Self {
        Self {
            payload_type: Self::local_payload_type(clock_rate),
            clock_rate,
            events: TelephoneEventFmtp::supported_dtmf(),
        }
    }
}

pub(super) fn match_telephone_event(
    payloads: &[RtpPayload<'_>],
    primary_pt: u8,
    primary_rate: u32,
) -> Option<super::NegotiatedTelephoneEvent> {
    use wire_codec::TextInspect;

    payloads.iter().find_map(|candidate| {
        let map = candidate.map;
        // RFC 7160 §4.1: RTCP is mandatory and we share the primary
        // audio SSRC, so we can only select its RTP timestamp clock.
        if map.payload_type == primary_pt
            || map.payload_type > 127
            || map.clock_rate != u64::from(primary_rate)
            || !matches!(map.encoding_params, None | Some(1))
            || !map
                .encoding_name
                .eq_ignore_ascii_case(iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT)
        {
            return None;
        }
        let events = match candidate.fmtp {
            Some(fmtp) => TelephoneEventFmtp::parse_text(&fmtp.params)
                .ok()?
                .restrict_to_dtmf()?,
            None => TelephoneEventFmtp::implicit_dtmf(),
        };
        Some(super::NegotiatedTelephoneEvent {
            payload_type: map.payload_type,
            clock_rate: primary_rate,
            events,
        })
    })
}

pub(super) struct MatchedRtx {
    pt: u8,
    params: RtxFmtp,
    source: RtpPayloadSource,
}

impl MatchedRtx {
    pub fn bind(self, ssrc: u32, remote_ssrc: Option<u32>) -> NegotiatedRtx {
        NegotiatedRtx {
            payload_type: self.pt,
            ssrc,
            remote_ssrc,
            rtx_time_ms: self.params.rtx_time,
            remote_source: Some(RemoteRtxSource {
                payload: self.source,
                apt: self.params.apt,
            }),
        }
    }
}

pub(super) fn match_rtx_for_pt(
    payloads: &[RtpPayload<'_>],
    primary_pt: u8,
    clock_rate: u64,
) -> Option<MatchedRtx> {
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
        (params.apt == primary_pt).then_some(MatchedRtx {
            pt: map.payload_type,
            params,
            source: candidate.source,
        })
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
