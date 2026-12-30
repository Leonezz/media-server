//! Client-side RFC 8866 / RFC 2326 SDP presentation parsing (`DESCRIBE`) and generation (`ANNOUNCE`)
//! using the same RTP mappings as the server.

use codec_common::{audio::AudioConfig, video::VideoConfig};
use rtp_adapter::{
    errors::RtpAdapterError,
    sdp::{RtpMediaParameters, RtpPayloadSource, RtpTrackSpec},
};
use rtp_formats::codec::vvc::VvcSendMode;
use rtp_session::srtp::SrtpProfile;
use rtsp_formats::sdp_extension::{control::RtspSDPControl, presentation_sdp};
use sdp_formats::{
    attributes::{
        SDPAttribute, crypto::SdpCryptoAttribute, fmtp::FormatParameters, rfc5576::Ssrc,
        rtcp::RtcpMux, rtpmap::RtpMap,
    },
    session::{
        SDPAttrManager, SDPBandwidthType, SDPMediaDescription, SDPMediaProtocol, SDPMediaType, Sdp,
    },
};
use url::Url;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    errors::{RtspClientError, RtspClientResult},
    url::resolve_rtsp_control_url,
};

pub(crate) const ANNOUNCE_PROFILE: SrtpProfile = SrtpProfile::AeadAes128Gcm;

#[derive(Clone)]
pub struct RtspTrackDescriptor {
    /// Original SDP location, before unsupported media sections are skipped.
    pub media_index: usize,
    pub source: RtpPayloadSource,
    pub media_type: SDPMediaType,
    pub setup_url: Url,
    pub control_raw: Option<String>,
    pub rtpmap: RtpMap,
    pub fmtp: Option<FormatParameters>,
    pub telephone_event: Option<(u8, u32)>,
    pub bandwidth_kbps: Option<u64>,
    pub crypto: Option<SdpCryptoAttribute>,
    pub remote_ssrcs: Vec<u32>,
    pub rtcp_mux_offered: bool,
}

impl std::fmt::Debug for RtspTrackDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspTrackDescriptor")
            .field("rtpmap", &self.rtpmap)
            .field("fmtp", &self.fmtp)
            .field("bandwidth_kbps", &self.bandwidth_kbps)
            .field(
                "srtp_suite",
                &self.crypto.as_ref().map(|c| c.suite.as_str()),
            )
            .finish_non_exhaustive()
    }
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

impl RtspPresentationPlan {
    /// Keep single-video presentations unlayered. A SETUP index is stable across
    /// RTP source changes and also identifies configurations with no RTP packet.
    pub(crate) fn video_layer_id(&self, track_index: usize) -> Option<String> {
        if self.tracks.get(track_index)?.media_type != SDPMediaType::Video {
            return None;
        }
        self.tracks
            .iter()
            .enumerate()
            .any(|(i, track)| i != track_index && track.media_type == SDPMediaType::Video)
            .then(|| format!("rtsp-{track_index}"))
    }
}

/// Outbound media tracks announced by an RTSP publisher (`ANNOUNCE` + `SETUP;mode=record` + `RECORD`).
#[derive(Clone, Default)]
pub struct RtspPublishTracks {
    pub audio: Option<AudioConfig>,
    pub video: Option<VideoConfig>,
}

impl std::fmt::Debug for RtspPublishTracks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspPublishTracks")
            .field("audio", &self.audio.is_some())
            .field("video", &self.video.is_some())
            .finish()
    }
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
    let sdp = sdp_text
        .parse::<Sdp>()
        .ctx(RtspClientError::ParseSdp, |error| {
            frame!("rtsp.parse_describe", bytes = sdp_text.len()).with_reason(error.diagnostic())
        })?;
    let session_control = extract_session_control(&sdp);
    let aggregate_url = resolve_rtsp_control_url(base_url, session_control.as_ref())?;

    let mut tracks = Vec::new();
    let mut first_error = None;
    let mut rejected = 0usize;
    for (media_index, media) in sdp.media_description.iter().enumerate() {
        if !matches!(
            media.media_line.media_type,
            SDPMediaType::Audio | SDPMediaType::Video
        ) {
            continue;
        }
        let candidate = RtpTrackSpec::select_with_source(media);
        // A bad encoding can coexist with a playable sibling media section.
        // Conflicting attributes are ambiguous and must still fail immediately.
        let rejected_payload = matches!(candidate, Err(RtpAdapterError::InvalidPayload(_)));
        let (RtpTrackSpec { map: rtpmap, fmtp }, source) = match candidate
            .ctx(RtspClientError::SelectTrack, |error| {
                frame!("rtsp.select_track", media_index).with_reason(error.diagnostic())
            }) {
            Ok(Some(track)) => track,
            Ok(None) => continue,
            Err(error) if rejected_payload => {
                rejected += 1;
                first_error.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let media_control = extract_media_control(media);
        let control_raw = media_control.as_ref().map(|c| c.url_to_str().to_owned());
        let setup_url = resolve_rtsp_control_url(&aggregate_url, media_control.as_ref())?;
        let bandwidth_kbps = extract_bandwidth_kbps(media);
        let crypto = select_supported_sdes_crypto(media)?;
        let remote_ssrcs = extract_media_ssrcs(media);

        let telephone_event = matches!(media.media_line.media_type, SDPMediaType::Audio)
            .then(|| RtpTrackSpec::find_telephone_event(media))
            .flatten()
            .filter(|&(pt, _)| pt != rtpmap.payload_type);
        tracks.push(RtspTrackDescriptor {
            media_index,
            source,
            media_type: media.media_line.media_type.clone(),
            setup_url,
            control_raw,
            rtpmap,
            fmtp,
            telephone_event,
            bandwidth_kbps,
            crypto,
            remote_ssrcs,
            rtcp_mux_offered: RtcpMux::offered_by(media),
        });
    }

    if tracks.is_empty() {
        return Err(first_error.unwrap_or(RtspClientError::NoSupportedMediaTracks));
    }
    if let Some(error) = first_error {
        log_failure!(
            DEBUG,
            "rtsp.skip_tracks",
            &error,
            error.diagnostic_or("rtsp.select_track"),
            "Skipped unusable media sections in a playable SDP",
            skipped = rejected,
            selected = tracks.len()
        );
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
    build_announce_presentation_with_srtp(base_url, tracks_spec, false)
}

/// Build an `ANNOUNCE` presentation, optionally using `RTP/SAVPF` and fresh RFC 4568 SDES
/// `a=crypto:` keys per track for RTSPS publishing.
pub fn build_announce_presentation_with_srtp(
    base_url: &Url,
    tracks_spec: &RtspPublishTracks,
    use_savpf: bool,
) -> RtspClientResult<RtspPresentationPlan> {
    build_announce_presentation_with_vvc_mode(
        base_url,
        tracks_spec,
        use_savpf,
        VvcSendMode::IN_ORDER,
    )
}

/// Build the presentation with an explicit H.266 sending policy.
pub fn build_announce_presentation_with_vvc_mode(
    base_url: &Url,
    tracks_spec: &RtspPublishTracks,
    use_savpf: bool,
    vvc_send_mode: VvcSendMode,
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

    let mut sdp_builder = presentation_sdp(session_name);
    let tracks = [
        tracks_spec
            .audio
            .as_ref()
            .map(RtpMediaParameters::from_audio_config),
        tracks_spec.video.as_ref().map(|config| {
            RtpMediaParameters::from_video_config_with_vvc_mode(config, vvc_send_mode)
        }),
    ];
    for (idx, params) in tracks.into_iter().flatten().enumerate() {
        let mut media = params
            .ctx(RtspClientError::BuildSdp, |e| {
                frame!("rtsp.announce_track", media_index = idx).with_reason(e.diagnostic())
            })?
            .into_rtp_avp_media()
            .attribute_extension(RtspSDPControl::Relative(format!("streamid={idx}")));
        if use_savpf {
            let mut key = vec![0u8; ANNOUNCE_PROFILE.master_key_salt_len()];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut key);
            media = media.attribute(SDPAttribute::Crypto(SdpCryptoAttribute::new(
                1,
                ANNOUNCE_PROFILE.sdes_suite_name(),
                key,
            )));
        }
        sdp_builder = sdp_builder.media_description(media);
    }

    let mut sdp = sdp_builder
        .build()
        .ctx(RtspClientError::BuildSdp, |error| {
            frame!(
                "rtsp.build_announce",
                audio = tracks_spec.audio.is_some(),
                video = tracks_spec.video.is_some()
            )
            .with_reason(error.diagnostic())
        })?;
    if use_savpf {
        for media in &mut sdp.media_description {
            media.media_line.protocol = SDPMediaProtocol::RtpSAvpF;
        }
    }
    let sdp_text = sdp.to_string();
    parse_describe_presentation(&sdp_text, base_url)
}

fn select_supported_sdes_crypto(
    media: &SDPMediaDescription,
) -> RtspClientResult<Option<SdpCryptoAttribute>> {
    let mut seen_tags = std::collections::HashSet::new();
    let mut selected = None;
    for attr in &media.attributes {
        let SDPAttribute::Crypto(crypto) = attr else {
            continue;
        };
        // RFC 4568 §9.1 requires unique crypto tag values within a media description.
        if !seen_tags.insert(crypto.tag) {
            return Err(RtspClientError::UnsupportedTransport {
                method: "SDP",
                detail: "duplicate SDES a=crypto tag in media description".to_owned(),
            });
        }
        if selected.is_none()
            && let Some(profile) = SrtpProfile::from_sdes_suite(&crypto.suite)
            && crypto.key_salt.len() == profile.master_key_salt_len()
        {
            selected = Some(crypto.clone());
        }
    }
    Ok(selected)
}

fn extract_media_ssrcs(media: &SDPMediaDescription) -> Vec<u32> {
    let mut ssrcs = Vec::new();
    for attr in &media.attributes {
        let SDPAttribute::Trivial(trivial) = attr else {
            continue;
        };
        if !trivial.name.eq_ignore_ascii_case("ssrc") {
            continue;
        }
        if let Some(value) = trivial.value.as_deref()
            && let Ok(ssrc) = Ssrc::source_id(value)
            && !ssrcs.contains(&ssrc)
        {
            ssrcs.push(ssrc);
        }
    }
    ssrcs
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

    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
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
    fn invalid_describe_keeps_the_numeric_source_and_redacts_the_description() {
        use yams_diagnostics::{DiagnosticReport, find_source};

        let base = Url::parse("rtsp://host/live?token=PRIVATE_TOKEN").unwrap();
        let text = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\nm=video 5000 RTP/AVP 97\r\na=rtpmap:97 H264/PRIVATE_FIELD\r\n";
        let error = parse_describe_presentation(text, &base).unwrap_err();
        assert!(matches!(error, RtspClientError::ParseSdp(_)));
        assert!(find_source::<std::num::ParseIntError>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "sdp.invalid_integer");
        let output = format!("{report} {error:?} {error}");
        for expected in [
            "rtsp.parse_describe",
            "rtpmap_clock_rate",
            "rtpmap.rs",
            "sdp.rs",
        ] {
            assert!(output.contains(expected), "{output}");
        }
        assert!(!output.contains("PRIVATE_"));
    }

    #[test]
    fn describe_keeps_preference_order_and_distinguishes_unknown_from_invalid() {
        use rtp_formats::codec::h264::paramters::errors::H264SDPError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let base = Url::parse("rtsp://host/live?token=PRIVATE_TOKEN").unwrap();
        let header = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n";
        let parse = |media: &str| parse_describe_presentation(&format!("{header}{media}"), &base);
        let unknown = "m=video 0 RTP/AVP 99\r\na=rtpmap:99 PRIVATE_CODEC/90000\r\n";
        assert!(matches!(
            parse(unknown),
            Err(RtspClientError::NoSupportedMediaTracks)
        ));
        let video = "m=video 0 RTP/AVP 99 97 96\r\na=rtpmap:99 PRIVATE_CODEC/90000\r\na=rtpmap:96 H264/48000\r\na=rtpmap:97 H264/90000\r\na=fmtp:97 max-fs=PRIVATE_FIELD\r\n";
        let audio = "m=audio 0 RTP/AVP 98\r\na=rtpmap:98 mpeg4-generic/48000/2\r\na=fmtp:98 sizeLength=PRIVATE_LENGTH;config=1190\r\n";
        for (media, index, pt, field) in [
            (format!("{unknown}{video}{audio}"), 1, 97, "max_fs"),
            (format!("{audio}{video}"), 0, 98, "size_length"),
        ] {
            let error = parse(&media).unwrap_err();
            assert!(matches!(error, RtspClientError::SelectTrack(_)));
            assert!(find_source::<std::num::ParseIntError>(&error).is_some());
            if pt == 97 {
                assert!(matches!(
                    find_source::<H264SDPError>(&error),
                    Some(H264SDPError::InvalidMaxFs(_))
                ));
            }
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.invalid_integer");
            let text = format!("{error} {error:?} {report}");
            for fact in [
                "rtsp.select_track".to_owned(),
                format!("media_index={index}"),
                "rtp.validate_payload".to_owned(),
                format!("pt={pt}"),
                format!("field={field}"),
            ] {
                assert!(text.contains(&fact), "{text}");
            }
            assert!(!text.contains("PRIVATE_"));
        }
        let good = video.replace("H264/48000", "VP8/90000");
        let track = parse(&good).unwrap().tracks.pop().unwrap();
        assert_eq!(track.rtpmap.payload_type, 96);
        assert!(track.fmtp.is_none());
        let other = "m=audio 0 RTP/AVP 100\r\na=rtpmap:100 opus/48000/2\r\na=control:streamid=1?token=PRIVATE_TRACK\r\n";
        let plan = parse(&format!("{video}{other}")).unwrap();
        assert_eq!(plan.tracks.len(), 1);
        assert_eq!(plan.tracks[0].rtpmap.payload_type, 100);
        assert!(!format!("{plan:?} {:?}", plan.tracks).contains("PRIVATE_"));
        let conflict = format!("{good}a=rtpmap:96 AV1/90000\r\n{other}");
        let error = parse(&conflict).unwrap_err();
        assert_eq!(
            DiagnosticReport::capture(&error).code(),
            "sdp.payload_conflict"
        );
    }

    #[test]
    fn describe_rejects_unavailable_video_bindings_without_losing_a_playable_sibling() {
        use yams_diagnostics::DiagnosticReport;

        let base = Url::parse("rtsp://host/live?token=PRIVATE_TOKEN").unwrap();
        for (binding, code) in [
            ("AV2/90000", "rtp.unsupported_video"),
            (
                "H266/90000\r\na=fmtp:96 sprop-max-don-diff=1;sprop-depack-buf-bytes=4294967295",
                "rtp.vvc_configuration",
            ),
            (
                "H266/90000\r\na=ssrc:7 fmtp:96 sprop-sps=PRIVATE_SET;sprop-pps=PRIVATE_PPS",
                "rtp.vvc_configuration",
            ),
        ] {
            let description = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
                 m=video 0 RTP/AVP 96\r\na=rtpmap:96 {binding}\r\na=control:bad?token=PRIVATE_VIDEO\r\n"
            );
            let err = parse_describe_presentation(&description, &base).unwrap_err();
            assert!(matches!(err, RtspClientError::SelectTrack(_)));
            let report = DiagnosticReport::capture(&err);
            assert_eq!(report.code(), code);
            assert!(!format!("{report} {err:?}").contains("PRIVATE_"));
            let playable = format!(
                "{description}m=video 0 RTP/AVP 120\r\na=rtpmap:120 H266/90000\r\na=control:good\r\n"
            );
            let plan = parse_describe_presentation(&playable, &base).unwrap();
            assert_eq!(plan.tracks.len(), 1);
            assert_eq!(plan.tracks[0].rtpmap.payload_type, 120);
            assert!(plan.tracks[0].fmtp.is_none());
        }
    }

    #[test]
    fn describe_preserves_static_mpa_and_dynamic_audio_preferences() {
        let base = Url::parse("rtsp://host/live/audio").unwrap();
        let parse = |pt: &str, mappings: &str| {
            let sdp = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=audio\r\nt=0 0\r\n\
                 m=audio 0 RTP/AVP {pt}\r\n{mappings}a=control:track1\r\n"
            );
            parse_describe_presentation(&sdp, &base)
        };
        let explicit = "a=rtpmap:105 AC3/44100/6\r\n";
        for (pts, attrs, expected) in [
            ("14", "", "14 MPA/90000"),
            ("14 105", explicit, "14 MPA/90000"),
            ("105 14", explicit, "105 AC3/44100/6"),
            ("105 14", "a=rtpmap:105 ac3/90000/2\r\n", "14 MPA/90000"),
            ("108", "a=rtpmap:108 mpa/90000\r\n", "108 mpa/90000"),
            ("109", "a=rtpmap:109 ac3/32000\r\n", "109 ac3/32000"),
        ] {
            let plan = parse(pts, attrs).unwrap();
            assert_eq!(plan.tracks[0].rtpmap.to_string(), expected);
            assert!(plan.tracks[0].fmtp.is_none());
        }
        let a = parse("14", "a=fmtp:14 layer=3;samplerate=44100\r\n").unwrap();
        assert_eq!(a.tracks[0].fmtp.as_ref().unwrap().fmt, 14);
        for (pt, attrs) in [
            ("14", "a=rtpmap:14 MPA/44100\r\n"),
            ("14", "a=rtpmap:14 MPA/90000/2\r\n"),
            ("14", "a=rtpmap:14 ac3/48000/6\r\n"),
            ("14", "a=fmtp:14 layer=2\r\n"),
            ("105", "a=rtpmap:105 ac3/90000\r\n"),
            ("105", "a=rtpmap:105 ac3/48000/7\r\n"),
            (
                "105",
                "a=rtpmap:105 ac3/48000/2\r\na=fmtp:105 config=0000\r\n",
            ),
            ("8", "a=rtpmap:8 MPA/90000\r\n"),
        ] {
            assert!(
                matches!(parse(pt, attrs), Err(RtspClientError::SelectTrack(_))),
                "{attrs}"
            );
        }
        for codec in ["MP3", "MPA-ROBUST", "EAC3"] {
            let attrs = format!("a=rtpmap:120 {codec}/90000\r\n");
            assert!(matches!(
                parse("120", &attrs),
                Err(RtspClientError::NoSupportedMediaTracks)
            ));
        }
    }

    #[test]
    fn announce_and_describe_publish_identical_inband_audio_mappings() {
        use codec_common::audio::{Ac3Config, Mp3Config, MpegVersion};
        let base = Url::parse("rtsp://host/live/audio").unwrap();
        for (config, expected) in [
            (
                AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg2, 22_050, 1).unwrap()),
                "14 MPA/90000",
            ),
            (
                AudioConfig::Ac3(Ac3Config::try_new(1, 8, 0, 7, true, 6).unwrap()),
                "112 ac3/44100/6",
            ),
        ] {
            let tracks = RtspPublishTracks::new(None, Some(config.clone()));
            let announced = build_announce_presentation(&base, &tracks).unwrap();
            let described = build_describe_sdp(&audio_source(config)).unwrap();
            let selected = RtpTrackSpec::select(&described.media_description[0])
                .unwrap()
                .unwrap();
            assert_eq!(announced.tracks[0].rtpmap.to_string(), expected);
            assert_eq!(selected.map.to_string(), expected);
            assert!(announced.tracks[0].fmtp.is_none() && selected.fmtp.is_none());
        }
    }

    #[test]
    fn describe_checks_aac_channels_against_program_elements_and_indexed_layouts() {
        use codec_common::errors::CodecCommonError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let base = Url::parse("rtsp://host/live?token=PRIVATE_TOKEN").unwrap();
        let parse = |channels: &str, config: &str| {
            let sdp = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=live\r\nt=0 0\r\n\
                 m=audio 0 RTP/AVP 98\r\na=rtpmap:98 mpeg4-generic/48000{channels}\r\n\
                 a=fmtp:98 streamtype=5;profile-level-id=1;mode=AAC-hbr;config={config};sizeLength=13;indexLength=3;indexDeltaLength=3\r\n\
                 a=control:track1\r\n"
            );
            parse_describe_presentation(&sdp, &base)
        };
        let mono = "118004C400000000";
        for (channels, config) in [("/1", mono), ("", mono), ("/8", "11B8")] {
            let presentation = parse(channels, config).unwrap();
            assert_eq!(presentation.tracks[0].rtpmap.payload_type, 98);
        }
        let conflict = parse("/2", mono).unwrap_err();
        let report = DiagnosticReport::capture(&conflict);
        assert_eq!(report.code(), "rtp.mapping");
        assert!(report.to_string().contains("field=channels"));

        let unknown = parse("/2", "118004C000000000").unwrap_err();
        assert!(matches!(
            find_source::<CodecCommonError>(&unknown),
            Some(CodecCommonError::UnknownAacChannels { configuration: 0 })
        ));
        let report = DiagnosticReport::capture(&unknown);
        assert_eq!(report.code(), "aac.channel_configuration");
        let output = format!("{unknown:?} {report}");
        for fact in [
            "rtsp.select_track",
            "rtp.validate_payload",
            "pt=98",
            "configuration=0",
        ] {
            assert!(output.contains(fact), "{output}");
        }
        assert!(!output.contains("PRIVATE_TOKEN"));
        assert!(!output.contains("118004C0"));
    }

    #[test]
    fn announce_and_describe_sdp_roundtrip_resolves_per_track_setup_urls() {
        let base_url: Url = "rtsp://127.0.0.1:8554/live/multi".parse().unwrap();
        let tracks = RtspPublishTracks::new(
            Some(VideoConfig::Vp9(Vp9VideoConfig::default())),
            Some(AudioConfig::Opus(OpusConfig::default())),
        );
        let mut plan = build_announce_presentation(&base_url, &tracks).unwrap();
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
        assert_eq!(plan.video_layer_id(1), None);
        plan.tracks.push(plan.tracks[1].clone());
        assert_eq!(plan.video_layer_id(0), None);
        assert_eq!(plan.video_layer_id(1).as_deref(), Some("rtsp-1"));
        assert_eq!(plan.video_layer_id(2).as_deref(), Some("rtsp-2"));

        // Video-only VP8 SDP also roundtrips cleanly
        let vp8_only =
            RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
        let vp8_plan = build_announce_presentation(&base_url, &vp8_only).unwrap();
        assert_eq!(vp8_plan.tracks.len(), 1);
        assert_eq!(vp8_plan.tracks[0].rtpmap.encoding_name, "VP8");
        assert_eq!(vp8_plan.video_layer_id(0), None);
        let alternate = build_announce_presentation_with_vvc_mode(
            &base_url,
            &vp8_only,
            false,
            VvcSendMode::slice_first(512).unwrap(),
        )
        .unwrap();
        assert_eq!(
            alternate.tracks[0].rtpmap.to_string(),
            vp8_plan.tracks[0].rtpmap.to_string()
        );
        assert!(alternate.tracks[0].fmtp.is_none());
        assert!(!alternate.sdp_text.contains("sprop-max-don-diff"));
    }

    fn audio_source(config: AudioConfig) -> StreamDescription {
        StreamDescription {
            snapshot: Default::default(),
            selected_layer: None,
            publish_protocol: PublishProtocol::RTSP,
            publisher_endpoint: Default::default(),
            publisher_attributes: Default::default(),
            track_ids: Default::default(),
            stream_id: StreamIdentifier::new("live".into(), "audio".into()).unwrap(),
            video_config: None,
            has_video: false,
            audio_config: Some(config),
            has_audio: true,
            publish_start_time: SystemTime::now(),
            subscriber_count: 0,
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
            let setup = RtspRequest::builder(RtspMethod::Setup, b.setup_url.clone())
                .version(RtspVersion::V1)
                .header(RtspHeader::CSeq, "2")
                .unwrap()
                .header(
                    RtspHeader::Transport,
                    "RTP/AVP;unicast;client_port=50000-50001",
                )
                .unwrap()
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
                    RtpTrivialPacket::decode_exact(server.pop_outbound_udp().unwrap().payload)
                        .unwrap();
                let ts = packet.header.timestamp;
                assert_eq!(packet.header.payload_type(), a.rtpmap.payload_type);
                let output = ingest.push_rtp(now, packet).unwrap();
                let Some(MediaFrame::Audio {
                    frame_info,
                    payload,
                }) = output.frames.last().map(|item| &item.frame)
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
        // A complete ASC with a reserved rate index cannot establish an RTP clock.
        let asc = AudioSpecificConfig::parse(&[0x16, 0x90]).unwrap();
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
        let mapping = RtpTrackSpec::select(&described.media_description[0])
            .unwrap()
            .unwrap()
            .map;
        assert_eq!(mapping.clock_rate, 48_000);
        assert_eq!(mapping.encoding_params, Some(2));
        assert_eq!(mapping.to_string(), announced.tracks[0].rtpmap.to_string());
    }

    #[test]
    fn duplicate_sdes_crypto_tag_rejected_and_media_ssrcs_extracted() {
        let base = Url::parse("rtsps://127.0.0.1:322/live/secure").unwrap();
        let c1 = SdpCryptoAttribute::new(1, "AEAD_AES_128_GCM", vec![1u8; 28]);
        let c2 = SdpCryptoAttribute::new(1, "AES_CM_128_HMAC_SHA1_80", vec![2u8; 30]);
        let dup_sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=dup\r\nt=0 0\r\n\
             m=video 0 RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n\
             a=control:track0\r\na=crypto:{c1}\r\na=crypto:{c2}\r\n"
        );
        let err = parse_describe_presentation(&dup_sdp, &base).unwrap_err();
        assert!(matches!(err, RtspClientError::UnsupportedTransport { .. }));

        let ok_sdp = format!(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=ok\r\nt=0 0\r\n\
             m=video 0 RTP/AVP 96\r\na=rtpmap:96 VP8/90000\r\n\
             a=control:track0\r\na=crypto:{c1}\r\na=ssrc:12345 cname:srv\r\na=ssrc:67890\r\n"
        );
        let plan = parse_describe_presentation(&ok_sdp, &base).unwrap();
        assert_eq!(plan.tracks[0].remote_ssrcs, vec![12345, 67890]);
    }
}
