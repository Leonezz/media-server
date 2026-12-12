//! RTP payload matching and codec preferences used by both offerers and answerers.

use codec_common::video::VideoCodecCommon;
use iana_formats::media_types::SUBTYPE_RTX;
use rtp_formats::{
    codec::rtx::RtxFmtp,
    payload_types::{RtpAudioCodec, RtpVideoCodec},
};
use sdp_formats::{attributes::SDPAttribute, session::SDPMediaDescription};

pub(super) const VIDEO_CODECS: [RtpVideoCodec; 5] = [
    RtpVideoCodec::H264,
    RtpVideoCodec::H265,
    RtpVideoCodec::Av1,
    RtpVideoCodec::Vp9,
    RtpVideoCodec::Vp8,
];
pub(super) const OPUS_FMTP: &str = "minptime=10;useinbandfec=1";

pub(super) fn default_video_fmtp(codec: RtpVideoCodec) -> Option<String> {
    match codec {
        RtpVideoCodec::H264 => Some(
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
        ),
        RtpVideoCodec::H265 | RtpVideoCodec::Vp8 => None,
        RtpVideoCodec::Vp9 => Some("profile-id=0".to_owned()),
        RtpVideoCodec::Av1 => Some("level-idx=8;profile=0;tier=0".to_owned()),
    }
}

fn find_fmtp_for_pt(media: &SDPMediaDescription, pt: u8) -> Option<String> {
    media.attributes.iter().find_map(|a| {
        if let SDPAttribute::Fmtp(f) = a
            && f.fmt == pt
        {
            Some(f.params.clone())
        } else {
            None
        }
    })
}

fn listed(media: &SDPMediaDescription, pt: u8) -> bool {
    media
        .media_line
        .format
        .iter()
        .any(|value| value.parse::<u8>() == Ok(pt))
}

/// Match the first supported video codec in `m=` format preference order.
pub(super) fn match_first_video_in_media(
    media: &SDPMediaDescription,
) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    for fmt_str in &media.media_line.format {
        let Ok(pt) = fmt_str.parse::<u8>() else {
            continue;
        };
        for attr in &media.attributes {
            if let SDPAttribute::RtpMap(rtpmap) = attr
                && rtpmap.payload_type == pt
                && rtpmap.clock_rate == 90_000
                && let Ok(codec) = rtpmap.encoding_name.parse::<RtpVideoCodec>()
            {
                return Some((pt, codec, find_fmtp_for_pt(media, pt)));
            }
        }
    }
    None
}

/// When sending a known source use that codec. Otherwise prefer supported
/// codecs in server order and retain the first equally ranked payload.
pub(super) fn match_video_codec(
    media: &SDPMediaDescription,
    preferred: Option<VideoCodecCommon>,
) -> Option<(u8, RtpVideoCodec, Option<String>)> {
    let preferred = preferred.map(RtpVideoCodec::try_from).transpose().ok()?;
    media
        .attributes
        .iter()
        .filter_map(|attr| {
            let SDPAttribute::RtpMap(map) = attr else {
                return None;
            };
            let codec = map.encoding_name.parse::<RtpVideoCodec>().ok()?;
            if preferred.is_some_and(|wanted| wanted != codec)
                || map.clock_rate != u64::from(codec.clock_rate())
                || !listed(media, map.payload_type)
            {
                return None;
            }
            Some((
                map.payload_type,
                codec,
                find_fmtp_for_pt(media, map.payload_type),
            ))
        })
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

pub(super) fn match_opus(media: &SDPMediaDescription) -> Option<(u8, Option<String>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && RtpAudioCodec::Opus.matches_encoding_name(&rtpmap.encoding_name)
            && listed(media, rtpmap.payload_type)
            && rtpmap.clock_rate == 48_000
        {
            return Some((
                rtpmap.payload_type,
                find_fmtp_for_pt(media, rtpmap.payload_type),
            ));
        }
    }
    None
}

pub(super) fn match_rtx_for_pt(
    media: &SDPMediaDescription,
    primary_pt: u8,
    clock_rate: u64,
) -> Option<(u8, Option<u32>)> {
    for attr in &media.attributes {
        if let SDPAttribute::RtpMap(rtpmap) = attr
            && rtpmap.encoding_name.eq_ignore_ascii_case(SUBTYPE_RTX)
            && listed(media, rtpmap.payload_type)
            && rtpmap.clock_rate == clock_rate
        {
            let matched_fmtp = media.attributes.iter().find_map(|a| {
                if let SDPAttribute::Fmtp(f) = a
                    && f.fmt == rtpmap.payload_type
                    && let Ok(parsed) = f.params.parse::<RtxFmtp>()
                    && parsed.apt == primary_pt
                {
                    Some((rtpmap.payload_type, parsed.rtx_time))
                } else {
                    None
                }
            });
            if matched_fmtp.is_some() {
                return matched_fmtp;
            }
        }
    }
    None
}
