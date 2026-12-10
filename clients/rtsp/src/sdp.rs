//! Client-side RFC 8866 / RFC 2326 SDP presentation parsing (`DESCRIBE`) and generation (`ANNOUNCE`)
//! across all 7 workspace codecs (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `AAC`, `Opus`).

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::VideoConfig,
};
use rtp_formats::{
    codec::{
        av1::RtpAv1Fmtp,
        h264::paramters::{
            builder::RtpH264FmtpBuilder, packetization_mode::PacketizationMode,
            rfc6184::RtpH264Fmtp,
        },
        hevc::RtpHevcFmtp,
        mpeg4_generic::parameters::rfc3640::RtpMpeg4Fmtp,
        opus::RtpOpusFmtp,
    },
    payload_types::{
        RtpCodec,
        rtp_payload_type::{
            audio_get_rtp_clockrate, audio_get_rtp_encoding_name, get_audio_rtp_payload_type,
            get_video_rtp_payload_type, video_get_rtp_clockrate, video_get_rtp_encoding_name,
        },
    },
};
use rtsp_formats::sdp_extension::control::RtspSDPControl;
use sdp_formats::{
    attributes::{SDPAttribute, fmtp::FormatParameters, rtpmap::RtpMap},
    builder::{SdpBuilder, SdpMediaBuilder},
    session::{
        SDPAddrType, SDPAttrManager, SDPBandwidthType, SDPMediaDescription, SDPMediaProtocol,
        SDPMediaType, SDPNetType, Sdp,
    },
};
use url::Url;

use crate::{
    errors::{RtspClientError, RtspClientResult},
    url::resolve_rtsp_control_url,
};

#[derive(Debug, Clone)]
pub struct RtspTrackDescriptor {
    pub media_type: SDPMediaType,
    pub setup_url: Url,
    pub control_raw: Option<String>,
    pub rtpmap: RtpMap,
    pub fmtp: Option<FormatParameters>,
    pub bandwidth_kbps: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RtspPresentationPlan {
    pub sdp: Sdp,
    pub sdp_text: String,
    pub aggregate_url: Url,
    pub tracks: Vec<RtspTrackDescriptor>,
}

/// Outbound media tracks announced by an RTSP publisher (`ANNOUNCE` + `SETUP;mode=record` + `RECORD`).
#[derive(Debug, Clone, Default)]
pub struct RtspPublishTracks {
    pub audio: Option<AudioConfig>,
    pub video: Option<VideoConfig>,
}

impl RtspPublishTracks {
    pub fn new(video: Option<VideoConfig>, audio: Option<AudioConfig>) -> Self {
        Self { audio, video }
    }

    pub fn is_empty(&self) -> bool {
        self.audio.is_none() && self.video.is_none()
    }
}

/// Parse an RTSP `DESCRIBE` SDP body against `base_url` (`Content-Base`, `Content-Location`,
/// or the `DESCRIBE` request URI), resolving aggregate and per-track `SETUP` URLs.
pub fn parse_describe_presentation(
    sdp_text: &str,
    base_url: &Url,
) -> RtspClientResult<RtspPresentationPlan> {
    let sdp: Sdp = sdp_text.parse()?;
    let session_control = extract_session_control(&sdp);
    let aggregate_url = resolve_rtsp_control_url(base_url, session_control.as_ref())?;

    let mut tracks = Vec::new();
    for media in &sdp.media_description {
        if !matches!(
            media.media_line.media_type,
            SDPMediaType::Audio | SDPMediaType::Video
        ) {
            continue;
        }
        let Some(rtpmap) = media.get_rtp_map() else {
            continue;
        };
        if rtpmap.encoding_name.parse::<RtpCodec>().is_err() {
            tracing::debug!(
                "skipping unsupported RTSP SDP track encoding '{}' (pt={})",
                rtpmap.encoding_name,
                rtpmap.payload_type
            );
            continue;
        }
        let fmtp = media.get_fmtp();
        let media_control = extract_media_control(media);
        let control_raw = media_control.as_ref().map(|c| c.url_to_str().to_owned());
        let setup_url = resolve_rtsp_control_url(&aggregate_url, media_control.as_ref())?;
        let bandwidth_kbps = extract_bandwidth_kbps(media);

        tracks.push(RtspTrackDescriptor {
            media_type: media.media_line.media_type.clone(),
            setup_url,
            control_raw,
            rtpmap,
            fmtp,
            bandwidth_kbps,
        });
    }

    if tracks.is_empty() {
        return Err(RtspClientError::NoSupportedMediaTracks);
    }

    Ok(RtspPresentationPlan {
        sdp,
        sdp_text: sdp_text.to_owned(),
        aggregate_url,
        tracks,
    })
}

/// Build an RFC 8866 / RFC 2326 `ANNOUNCE` SDP and resolved per-track `SETUP` presentation plan
/// from [`RtspPublishTracks`].
pub fn build_announce_presentation(
    base_url: &Url,
    tracks_spec: &RtspPublishTracks,
) -> RtspClientResult<RtspPresentationPlan> {
    if tracks_spec.is_empty() {
        return Err(RtspClientError::NoSupportedMediaTracks);
    }

    let session_name = base_url.path().trim_start_matches('/').to_owned();
    let session_name = if session_name.is_empty() {
        "yams-rtsp-client".to_owned()
    } else {
        session_name
    };

    let mut sdp_builder = SdpBuilder::new()
        .version(0)
        .origin_user_name("-".to_owned())
        .origin_session_id(0)
        .origin_session_version(0)
        .origin_net_type(SDPNetType::IN)
        .origin_addr_type(SDPAddrType::IP4)
        .origin_unicast_address("0.0.0.0".to_owned())
        .session_name(session_name)
        .connection_info(
            SDPNetType::IN,
            SDPAddrType::IP4,
            "0.0.0.0".to_owned(),
            None,
            None,
        )
        .attribute_extension(RtspSDPControl::Asterisk)
        .time_info(0, 0, Vec::new());

    let mut next_stream_idx = 0usize;

    if let Some(ref audio_config) = tracks_spec.audio {
        let codec_id: AudioCodecCommon = audio_config.into();
        let payload_type = get_audio_rtp_payload_type(codec_id).ok_or_else(|| {
            RtspClientError::Protocol(format!("unsupported RTSP audio codec: {codec_id:?}"))
        })?;
        let encoding_name = audio_get_rtp_encoding_name(codec_id).ok_or_else(|| {
            RtspClientError::Protocol(format!("missing RTP audio encoding name: {codec_id:?}"))
        })?;
        let (clock_rate, encoding_params) = match audio_config {
            AudioConfig::AAC(_) => {
                let fmt = audio_config.audio_format().map_err(|e| {
                    RtspClientError::Protocol(format!("invalid AAC audio config: {e}"))
                })?;
                (
                    u64::from(fmt.sample_rate.as_hz()),
                    Some(u64::from(fmt.channels.count())),
                )
            }
            AudioConfig::Opus(_) => {
                let rate = audio_get_rtp_clockrate(codec_id).ok_or_else(|| {
                    RtspClientError::Protocol(format!("missing RTP audio clockrate: {codec_id:?}"))
                })?;
                (rate, Some(2))
            }
        };
        let control_rel = format!("streamid={next_stream_idx}");
        next_stream_idx += 1;

        let mut audio_sdp = SdpMediaBuilder::new()
            .media_type(SDPMediaType::Audio)
            .port(0.into())
            .protocol(SDPMediaProtocol::RtpAvp)
            .media_format(payload_type.to_string())
            .attribute_extension(RtspSDPControl::Relative(control_rel))
            .rtpmap(RtpMap {
                payload_type,
                encoding_name: encoding_name.to_owned(),
                clock_rate,
                encoding_params,
            });

        match audio_config {
            AudioConfig::AAC(aac_config) => {
                let audio_fmtp: RtpMpeg4Fmtp = aac_config.as_ref().try_into()?;
                audio_sdp = audio_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: audio_fmtp.to_string(),
                });
            }
            AudioConfig::Opus(opus_config) => {
                let audio_fmtp = RtpOpusFmtp::from(opus_config);
                audio_sdp = audio_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: audio_fmtp.to_string(),
                });
            }
        }
        sdp_builder = sdp_builder.media_description(audio_sdp.build());
    }

    if let Some(ref video_config) = tracks_spec.video {
        let codec_id = video_config.into();
        let payload_type = get_video_rtp_payload_type(codec_id).ok_or_else(|| {
            RtspClientError::Protocol(format!("unsupported RTSP video codec: {codec_id:?}"))
        })?;
        let encoding_name = video_get_rtp_encoding_name(codec_id).ok_or_else(|| {
            RtspClientError::Protocol(format!("missing RTP video encoding name: {codec_id:?}"))
        })?;
        let clock_rate = video_get_rtp_clockrate(codec_id).ok_or_else(|| {
            RtspClientError::Protocol(format!("missing RTP video clockrate: {codec_id:?}"))
        })?;
        let control_rel = format!("streamid={next_stream_idx}");

        let mut video_sdp = SdpMediaBuilder::new()
            .media_type(SDPMediaType::Video)
            .port(0.into())
            .protocol(SDPMediaProtocol::RtpAvp)
            .media_format(payload_type.to_string())
            .attribute_extension(RtspSDPControl::Relative(control_rel))
            .rtpmap(RtpMap {
                payload_type,
                encoding_name: encoding_name.to_owned(),
                clock_rate,
                encoding_params: None,
            });

        match video_config {
            VideoConfig::H264(h264_config) => {
                let mut video_fmtp: RtpH264Fmtp = RtpH264FmtpBuilder::from(h264_config.as_ref())
                    .packetization_mode(PacketizationMode::NonInterleaved)
                    .build();
                video_fmtp.fmt = payload_type;
                video_sdp = video_sdp.fmtp(FormatParameters::from(video_fmtp));
            }
            VideoConfig::Hevc(hevc_config) => {
                let params = RtpHevcFmtp::from(hevc_config.as_ref()).to_string();
                if !params.is_empty() {
                    video_sdp = video_sdp.fmtp(FormatParameters {
                        fmt: payload_type,
                        params,
                    });
                }
            }
            VideoConfig::Av1(av1_config) => {
                let params = RtpAv1Fmtp::from(&av1_config.av1c).to_string();
                if !params.is_empty() {
                    video_sdp = video_sdp.fmtp(FormatParameters {
                        fmt: payload_type,
                        params,
                    });
                }
            }
            VideoConfig::Vp8(_) => {}
            VideoConfig::Vp9(vp9_config) => {
                video_sdp = video_sdp.fmtp(FormatParameters {
                    fmt: payload_type,
                    params: format!("profile-id={}", vp9_config.vpcc.profile.as_u8()),
                });
            }
        }
        sdp_builder = sdp_builder.media_description(video_sdp.build());
    }

    let sdp = sdp_builder.build();
    let sdp_text = sdp.to_string();
    parse_describe_presentation(&sdp_text, base_url)
}

fn extract_session_control(sdp: &Sdp) -> Option<RtspSDPControl> {
    if let Some(ctrl) = sdp.get_extension_attr::<RtspSDPControl>() {
        return Some(ctrl);
    }
    find_trivial_control(&sdp.attributes)
}

fn extract_media_control(media: &SDPMediaDescription) -> Option<RtspSDPControl> {
    if let Some(ctrl) = media.get_extension_attr::<RtspSDPControl>() {
        return Some(ctrl);
    }
    find_trivial_control(&media.attributes)
}

fn find_trivial_control(attrs: &[SDPAttribute]) -> Option<RtspSDPControl> {
    attrs.iter().find_map(|attr| {
        if let SDPAttribute::Trivial(trivial) = attr
            && trivial.name == "control"
        {
            RtspSDPControl::try_from(trivial).ok()
        } else {
            None
        }
    })
}

fn extract_bandwidth_kbps(media: &SDPMediaDescription) -> Option<u64> {
    media.bandwidth.iter().find_map(|bw| {
        if matches!(bw.bw_type, SDPBandwidthType::AS) {
            Some(bw.bandwidth)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use codec_common::{
        audio::OpusConfig,
        video::{Vp8VideoConfig, Vp9VideoConfig},
    };

    use super::*;

    #[test]
    fn announce_and_describe_sdp_roundtrip_resolves_per_track_setup_urls() {
        let base_url: Url = "rtsp://127.0.0.1:8554/live/multi".parse().unwrap();
        let tracks = RtspPublishTracks::new(
            Some(VideoConfig::Vp9(Vp9VideoConfig::default())),
            Some(AudioConfig::Opus(OpusConfig::default())),
        );
        let plan = build_announce_presentation(&base_url, &tracks).unwrap();
        assert_eq!(plan.aggregate_url, base_url);
        assert_eq!(plan.tracks.len(), 2);
        assert_eq!(plan.tracks[0].media_type, SDPMediaType::Audio);
        assert_eq!(
            plan.tracks[0].setup_url.as_str(),
            "rtsp://127.0.0.1:8554/live/multi/streamid=0"
        );
        assert_eq!(plan.tracks[1].media_type, SDPMediaType::Video);
        assert_eq!(
            plan.tracks[1].setup_url.as_str(),
            "rtsp://127.0.0.1:8554/live/multi/streamid=1"
        );

        // Video-only VP8 SDP also roundtrips cleanly
        let vp8_only =
            RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
        let vp8_plan = build_announce_presentation(&base_url, &vp8_only).unwrap();
        assert_eq!(vp8_plan.tracks.len(), 1);
        assert_eq!(vp8_plan.tracks[0].rtpmap.encoding_name, "VP8");

        // AAC 48kHz stereo ANNOUNCE SDP must advertise actual sample rate & channels (`mpeg4-generic/48000/2`)
        let asc =
            codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::parse(&[
                0x11, 0x90,
            ])
            .unwrap();
        let aac_tracks = RtspPublishTracks::new(None, Some(AudioConfig::AAC(Box::new(asc))));
        let aac_plan = build_announce_presentation(&base_url, &aac_tracks).unwrap();
        assert_eq!(aac_plan.tracks.len(), 1);
        let rtpmap = &aac_plan.tracks[0].rtpmap;
        assert_eq!(rtpmap.encoding_name, "mpeg4-generic");
        assert_eq!(rtpmap.clock_rate, 48_000);
        assert_eq!(rtpmap.encoding_params, Some(2));
        let egress = rtp_adapter::engine::RtpEgressTrackEngine::from_sdp(
            0x1234_5678,
            rtpmap,
            aac_plan.tracks[0].fmtp.as_ref(),
            1200,
        )
        .unwrap();
        assert_eq!(egress.clock_rate(), 48_000);
    }
}
