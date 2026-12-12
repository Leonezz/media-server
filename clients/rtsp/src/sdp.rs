//! Client-side RFC 8866 / RFC 2326 SDP presentation parsing (`DESCRIBE`) and generation (`ANNOUNCE`)
//! across all 7 workspace codecs (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`, `AAC`, `Opus`).

use codec_common::{audio::AudioConfig, video::VideoConfig};
use rtp_adapter::sdp::RtpMediaParameters;
use rtp_formats::payload_types::RtpCodec;
use rtsp_formats::sdp_extension::control::RtspSDPControl;
use sdp_formats::{
    attributes::{SDPAttribute, fmtp::FormatParameters, rtpmap::RtpMap},
    builder::SdpBuilder,
    session::{
        SDPAddrType, SDPAttrManager, SDPBandwidthType, SDPMediaDescription, SDPMediaType,
        SDPNetType, Sdp,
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

#[derive(Clone)]
pub struct RtspPresentationPlan {
    pub sdp: Sdp,
    pub sdp_text: String,
    pub aggregate_url: Url,
    pub tracks: Vec<RtspTrackDescriptor>,
}

impl std::fmt::Debug for RtspPresentationPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspPresentationPlan")
            .field("track_count", &self.tracks.len())
            .finish_non_exhaustive()
    }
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
    let sdp: Sdp = sdp_text.parse().map_err(|_| RtspClientError::InvalidSdp)?;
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
                "skipping unsupported RTSP SDP track (pt={})",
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

    let tracks = [
        tracks_spec
            .audio
            .as_ref()
            .map(RtpMediaParameters::from_audio_config),
        tracks_spec
            .video
            .as_ref()
            .map(RtpMediaParameters::from_video_config),
    ];
    for (idx, params) in tracks.into_iter().flatten().enumerate() {
        let media = params?
            .into_rtp_avp_media()
            .attribute_extension(RtspSDPControl::Relative(format!("streamid={idx}")))
            .build();
        sdp_builder = sdp_builder.media_description(media);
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
    use std::time::{Duration, Instant, SystemTime};

    use codec_aac::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, sampling_frequency_index::SamplingFrequencyIndex,
    };
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, OpusConfig},
        video::{Vp8VideoConfig, Vp9VideoConfig},
    };

    use media_core::MediaFrame;
    use rtp_adapter::RtpIngestTrackEngine;
    use rtp_formats::packet::RtpTrivialPacket;
    use rtp_session::clock::ClockAnchor;
    use rtsp_formats::{
        consts::{methods::RtspMethod, version::RtspVersion},
        header::RtspHeader,
        request::RtspRequest,
    };
    use rtsp_server::engine::{RtspDirection, RtspServerEngine, build_describe_sdp};
    use stream_center::{events::StreamDescription, stream_source::PublishProtocol};
    use stream_types::StreamIdentifier;
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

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
    }

    fn audio_source(config: AudioConfig) -> StreamDescription {
        StreamDescription {
            snapshot: Default::default(),
            selected_layer: None,
            publish_protocol: PublishProtocol::RTSP,
            publisher_endpoint: Default::default(),
            publisher_attributes: Default::default(),
            track_ids: Default::default(),
            stream_id: StreamIdentifier {
                app: "live".into(),
                stream_name: "audio".into(),
            },
            video_config: None,
            has_video: false,
            audio_config: Some(config),
            has_audio: true,
            publish_start_time: SystemTime::now(),
            subscribers: Default::default(),
        }
    }

    #[test]
    fn aac_announce_describe_and_setup_use_the_same_clock_and_channels() {
        let url: Url = "rtsp://127.0.0.1:8554/live/audio".parse().unwrap();
        for (asc, hz, channels) in [([0x11, 0x90], 48_000, 2), ([0x12, 0x08], 44_100, 1)] {
            let config = AudioConfig::from(AudioSpecificConfig::parse(&asc).unwrap());
            let format = config.audio_format().unwrap();
            let tracks = RtspPublishTracks::new(None, Some(config.clone()));
            let announced = build_announce_presentation(&url, &tracks).unwrap();
            let sdp = build_describe_sdp(&audio_source(config)).unwrap();
            let described = parse_describe_presentation(&sdp.to_string(), &url).unwrap();
            let a = &announced.tracks[0];
            let b = &described.tracks[0];
            assert_eq!(a.rtpmap.encoding_name, "mpeg4-generic");
            assert_eq!(a.rtpmap.clock_rate, hz);
            assert_eq!(a.rtpmap.encoding_params, Some(channels));
            assert_eq!(a.rtpmap.to_string(), b.rtpmap.to_string());
            assert_eq!(a.fmtp.as_ref().unwrap().fmt, a.rtpmap.payload_type);
            assert_eq!(
                a.fmtp.as_ref().unwrap().to_string(),
                b.fmtp.as_ref().unwrap().to_string()
            );
            assert_eq!(a.setup_url.path(), "/live/audio/streamid=0");
            assert_eq!(b.setup_url.path(), "/live/audio/control=audio");

            let now = Instant::now();
            let mut server = RtspServerEngine::new(ClockAnchor::new(now, SystemTime::now()));
            server
                .set_presentation(sdp, url.clone(), RtspDirection::Play)
                .unwrap();
            let setup = RtspRequest::builder()
                .method(RtspMethod::Setup)
                .uri(b.setup_url.clone())
                .version(RtspVersion::V1)
                .header(RtspHeader::CSeq, "2")
                .header(
                    RtspHeader::Transport,
                    "RTP/AVP;unicast;client_port=50000-50001",
                )
                .build()
                .unwrap();
            let plan = server.prepare_setup(&setup).unwrap();
            plan.stage(now, 42, "audio".into(), Some((60000, 60001)), 1.0)
                .unwrap()
                .commit();
            server.mark_playing(false);
            let mut ingest = RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Audio,
                &a.rtpmap,
                a.fmtp.as_ref(),
                16,
                Duration::from_millis(120),
            )
            .unwrap();
            let timestamps = [0, 100].map(|ms| {
                let frame = MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::CodedFrames,
                        format.sample_rate,
                        format.sample_format,
                        format.channels,
                        ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(&[1, 2, 3, 4]),
                };
                server
                    .push_egress_frame(now + Duration::from_millis(ms), frame)
                    .unwrap();
                let packet =
                    RtpTrivialPacket::decode_from_bytes(server.pop_outbound_udp().unwrap().payload)
                        .unwrap();
                let ts = packet.header.timestamp;
                assert_eq!(packet.header.payload_type, a.rtpmap.payload_type);
                let output = ingest.push_rtp(now, packet).unwrap();
                let Some(MediaFrame::Audio {
                    frame_info,
                    payload,
                }) = output.frames.last()
                else {
                    panic!("expected AAC frame, got {:?}", output.frames);
                };
                assert_eq!(frame_info.format, format);
                assert_eq!(payload.as_ref(), &[1, 2, 3, 4]);
                ts
            });
            assert_eq!(timestamps[1].wrapping_sub(timestamps[0]), hz as u32 / 10);
        }
    }

    #[test]
    fn invalid_asc_is_rejected_and_mono_opus_keeps_the_fixed_rtp_mapping() {
        let url: Url = "rtsp://127.0.0.1:8554/live/audio".parse().unwrap();
        let mut asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        asc.sampling_frequency_index = SamplingFrequencyIndex::Escape;
        asc.sampling_frequency = None;
        let invalid = AudioConfig::from(asc);
        assert!(build_describe_sdp(&audio_source(invalid.clone())).is_err());
        assert!(
            build_announce_presentation(&url, &RtspPublishTracks::new(None, Some(invalid)))
                .is_err()
        );

        let mono = AudioConfig::Opus(OpusConfig {
            channels: ChannelLayout::Mono,
            ..Default::default()
        });
        let described = build_describe_sdp(&audio_source(mono.clone())).unwrap();
        let announced =
            build_announce_presentation(&url, &RtspPublishTracks::new(None, Some(mono))).unwrap();
        let mapping = described.media_description[0].get_rtp_map().unwrap();
        assert_eq!(mapping.clock_rate, 48_000);
        assert_eq!(mapping.encoding_params, Some(2));
        assert_eq!(mapping.to_string(), announced.tracks[0].rtpmap.to_string());
    }
}
