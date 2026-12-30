//! Codec-derived RTP attributes shared by publishers and players.

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioConfig, AudioFormat, MpegVersion, OpusConfig},
    video::{VideoCodecCommon, VideoConfig},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use iana_formats::rtp_parameters::{from_static_payload_type, is_dynamic_payload_type};
use rtp_formats::{
    codec::{
        av1::RtpAv1Fmtp,
        framed_audio::{FramedAudio, MpaFmtp},
        h264::paramters::{
            builder::RtpH264FmtpBuilder, packetization_mode::PacketizationMode,
            rfc6184::RtpH264Fmtp,
        },
        hevc::RtpHevcFmtp,
        mp2t::{MP2T_CLOCK_RATE, MP2T_STATIC_PT},
        mpeg4_generic::{
            packet::sequencer::RtpMpeg4GenericSequencer, parameters::rfc3640::RtpMpeg4Fmtp,
        },
        opus::RtpOpusFmtp,
        sample_audio::SampleAudioKind,
        vp8::RtpVp8Fmtp,
        vp9::RtpVp9Fmtp,
        vvc::{RtpVvcBinding, RtpVvcFmtp, VvcSendMode},
    },
    errors::RtpError,
    payload_types::{
        RtpAudioCodec, RtpCodec, RtpVideoCodec,
        rtp_payload_type::{G722_AUDIO, MPA_AUDIO, PCMA_AUDIO, PCMU_AUDIO},
    },
};
pub use sdp_formats::session::{RtpMapSource, RtpPayloadSource};
use sdp_formats::{
    attributes::{
        SDPAttribute, extension::SdpAttributeExtension, fmtp::FormatParameters, rfc5576::Ssrc,
        rtpmap::RtpMap,
    },
    builder::SdpMediaBuilder,
    session::{SDPMediaDescription, SDPMediaProtocol, SDPMediaType},
};

use wire_codec::TextInspect;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{RtpAdapterError, RtpAdapterResult};
use crate::framed_audio::AudioSpec;

#[derive(Debug, Clone)]
pub struct RtpMediaParameters {
    pub rtpmap: RtpMap,
    pub fmtp: Option<FormatParameters>,
    media_type: SDPMediaType,
}

impl RtpMediaParameters {
    pub fn from_audio_config(config: &AudioConfig) -> RtpAdapterResult<Self> {
        let (codec, clock_rate, channels, params) = match config {
            AudioConfig::AAC(asc) => {
                let format = config.audio_format()?;
                let hz = format.sample_rate.as_hz();
                if hz == 0 {
                    return Err(RtpAdapterError::InvalidAacRate);
                }
                let params = RtpMpeg4Fmtp::try_from(asc.as_ref())?;
                (
                    RtpAudioCodec::Mpeg4Generic,
                    hz,
                    Some(format.channels.count()),
                    Some(params.to_string()),
                )
            }
            AudioConfig::Opus(opus) => {
                // RFC 7587 always signals opus/48000/2, including mono sources.
                let codec = RtpAudioCodec::Opus;
                (
                    codec,
                    codec.default_clock_rate(),
                    codec.rtp_channels(),
                    Some(RtpOpusFmtp::from(opus).to_string()),
                )
            }
            AudioConfig::Mp3(mp3) => {
                if mp3.version() == MpegVersion::Mpeg25 {
                    return Err(RtpError::UnsupportedMpaVersion.into());
                }
                // RFC 3555 §4.1.17: MPA has no rtpmap channel parameter.
                (
                    RtpAudioCodec::Mpa,
                    RtpAudioCodec::Mpa.default_clock_rate(),
                    None,
                    None,
                )
            }
            AudioConfig::Ac3(ac3) => (
                RtpAudioCodec::Ac3,
                ac3.sample_rate(),
                Some(ac3.channels()),
                None,
            ),
            AudioConfig::Eac3(_) => {
                return Err(RtpError::UnsupportedAudioCodec(config.into()).into());
            }
            AudioConfig::G711(g711) => {
                let codec = match g711.law() {
                    codec_common::audio::G711Law::MuLaw => RtpAudioCodec::Pcmu,
                    codec_common::audio::G711Law::ALaw => RtpAudioCodec::Pcma,
                };
                (codec, g711.sample_rate(), Some(g711.channels()), None)
            }
            AudioConfig::G722(g722) => (
                RtpAudioCodec::G722,
                // RFC 3551 §4.5.2 keeps G.722's RTP clock at 8 kHz even though PCM is 16 kHz.
                g722.rtp_clock_rate(),
                Some(g722.channels()),
                None,
            ),
        };
        let payload_type = codec.default_payload_type();
        Ok(Self {
            media_type: SDPMediaType::Audio,
            rtpmap: RtpMap {
                payload_type,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: clock_rate.into(),
                encoding_params: channels.map(u64::from),
            },
            fmtp: params.map(|params| FormatParameters {
                fmt: payload_type,
                params,
            }),
        })
    }

    pub fn from_video_config(config: &VideoConfig) -> RtpAdapterResult<Self> {
        Self::from_video_config_with_vvc_mode(config, VvcSendMode::IN_ORDER)
    }

    /// Select the local H.266 packetization policy. Other codecs retain
    /// their own declarations regardless of this preference.
    pub fn from_video_config_with_vvc_mode(
        config: &VideoConfig,
        mode: VvcSendMode,
    ) -> RtpAdapterResult<Self> {
        config.validate_parameter_sets()?;
        let params = match config {
            VideoConfig::H264(h264) => RtpH264FmtpBuilder::try_from(h264.as_ref())?
                .packetization_mode(PacketizationMode::NonInterleaved)
                .build()
                .to_string(),
            VideoConfig::Hevc(hevc) => RtpHevcFmtp::try_from(hevc.as_ref())?.to_string(),
            VideoConfig::Vvc(vvc) => RtpVvcFmtp::from_config(vvc, mode)?.to_string(),
            VideoConfig::Av1(av1) => RtpAv1Fmtp::from(&av1.av1c).to_string(),
            VideoConfig::Av2(_) => {
                return Err(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2).into());
            }
            VideoConfig::Vp8(_) => String::new(),
            VideoConfig::Vp9(vp9) => format!("profile-id={}", vp9.vpcc.profile.as_u8()),
        };
        let codec = RtpVideoCodec::try_from(VideoCodecCommon::from(config))?;
        let payload_type = codec.default_payload_type();
        Ok(Self {
            media_type: SDPMediaType::Video,
            rtpmap: RtpMap {
                payload_type,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: codec.clock_rate().into(),
                encoding_params: None,
            },
            fmtp: (!params.is_empty()).then_some(FormatParameters {
                fmt: payload_type,
                params,
            }),
        })
    }

    /// Build a transport-neutral track description for RTP/AVP. The caller supplies control URLs.
    pub fn into_rtp_avp_media(self) -> SdpMediaBuilder {
        let media = SdpMediaBuilder::new(
            self.media_type,
            0.into(),
            SDPMediaProtocol::RtpAvp,
            self.rtpmap.payload_type.to_string(),
        )
        .rtpmap(self.rtpmap);
        match self.fmtp {
            Some(fmtp) => media.fmtp(fmtp),
            None => media,
        }
    }

    /// Build a transport-neutral RTP/AVP track with RFC 4733 telephone events.
    /// The event and primary PT share an SSRC and timestamp origin, so keep a
    /// single RTP clock (RFC 7160 §4.1). This is not always the PCM sample rate.
    pub fn into_rtp_avp_media_with_dtmf(self) -> SdpMediaBuilder {
        let is_audio = self.media_type == SDPMediaType::Audio;
        let primary_pt = self.rtpmap.payload_type;
        let clock_rate = self.rtpmap.clock_rate;
        let mut media = self.into_rtp_avp_media();
        let te_pt = rtp_formats::payload_types::rtp_payload_type::TELEPHONE_EVENT_AUDIO;
        if is_audio && primary_pt != te_pt {
            media = media
                .media_format(te_pt.to_string())
                .rtpmap(RtpMap {
                    payload_type: te_pt,
                    encoding_name: iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT.to_owned(),
                    clock_rate,
                    encoding_params: None,
                })
                .fmtp(FormatParameters {
                    fmt: te_pt,
                    params:
                        rtp_formats::codec::telephone_event::TelephoneEventFmtp::supported_dtmf()
                            .to_string(),
                });
        }
        media
    }
}

/// Validated optional FEC payload associations declared in an SDP media section.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpFecAssociations {
    pub red_pt: Option<u8>,
    pub ulpfec_pt: Option<u8>,
    pub flexfec: Option<(u8, u64)>,
}

/// Supply only implicit mappings allowed for this medium and profile. Keep
/// them outside the original attribute list so they never acquire wire indices.
fn static_mappings(media: &SDPMediaDescription, kind: SDPMediaType, allowed: &[u8]) -> Vec<RtpMap> {
    if media.media_line.media_type != kind
        || !matches!(media.media_line.protocol, SDPMediaProtocol::RtpAvp)
    {
        return Vec::new();
    }
    allowed
        .iter()
        .copied()
        .filter(|&pt| {
            media
                .media_line
                .format
                .iter()
                .any(|fmt| fmt.parse() == Ok(pt))
                && !media
                    .attributes
                    .iter()
                    .any(|attr| matches!(attr, SDPAttribute::RtpMap(map) if map.payload_type == pt))
        })
        .filter_map(from_static_payload_type)
        .map(|info| RtpMap {
            payload_type: info.pt,
            encoding_name: info.encoding_name.to_owned(),
            clock_rate: u64::from(info.clock_rate),
            encoding_params: info.channels.map(u64::from),
        })
        .collect()
}

/// A media payload selected independently of RTP control and transport policy.
#[derive(Debug, Clone)]
pub struct RtpTrackSpec {
    pub map: RtpMap,
    pub fmtp: Option<FormatParameters>,
}

impl RtpTrackSpec {
    /// Skip unknown encodings and prefer the first usable offer. When all
    /// recognized offers fail, keep the first failure in m= preference order.
    pub fn select(media: &SDPMediaDescription) -> RtpAdapterResult<Option<Self>> {
        Ok(Self::select_with_source(media)?.map(|(spec, _)| spec))
    }

    /// The same selection with the actual m= and attribute occurrences.
    /// These indices are relative to `media`, never to the filtered track list.
    pub fn select_with_source(
        media: &SDPMediaDescription,
    ) -> RtpAdapterResult<Option<(Self, RtpPayloadSource)>> {
        let defaults = static_mappings(
            media,
            SDPMediaType::Audio,
            &[PCMU_AUDIO, PCMA_AUDIO, G722_AUDIO, MPA_AUDIO],
        );
        let mut first_error = None;
        for candidate in media.rtp_payloads_with_static(&defaults)? {
            let map = candidate.map;
            let selected = Self::validate(Some(&media.media_line.media_type), map, candidate.fmtp)
                .and_then(|(_, payload)| match payload {
                    PreparedPayload::Vvc(_) => Self::check_vvc_sources(media, map.payload_type)
                        .ctx(RtpAdapterError::InvalidPayload, |error| {
                            frame!("rtp.validate_vvc_sources", pt = map.payload_type)
                                .with_reason(error.diagnostic())
                        }),
                    _ => Ok(()),
                });
            match selected {
                Ok(()) => {
                    let spec = Self {
                        map: map.clone(),
                        fmtp: candidate.fmtp.cloned(),
                    };
                    return Ok(Some((spec, candidate.source)));
                }
                Err(RtpAdapterError::Rtp(RtpError::UnsupportedEncodingName { .. })) => continue,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(None), Err)
    }

    // RFC 9328 §7.3.1 confines source-level parameter sets to one SSRC.
    // A track-wide reader cannot safely use them, including after an SSRC switch.
    fn check_vvc_sources(media: &SDPMediaDescription, pt: u8) -> RtpAdapterResult<()> {
        for attr in media.attributes.iter().filter(|a| Ssrc::match_attribute(a)) {
            if Ssrc::format_parameters(attr)?.is_some_and(|f| f.fmt == pt) {
                return Err(RtpError::VvcConfiguration("source-specific fmtp").into());
            }
        }
        Ok(())
    }

    /// Select an RFC 2250 `MP2T` payload specification from an SDP media section,
    /// using the same `rtp_payloads()` join and duplicate/conflict checks as elementary codecs.
    /// Static PT 33 implies `MP2T/90000` only when no explicit `a=rtpmap:33` contradicts it.
    pub fn select_mp2t(media: &SDPMediaDescription) -> RtpAdapterResult<Option<Self>> {
        let defaults = static_mappings(media, SDPMediaType::Video, &[MP2T_STATIC_PT]);
        for candidate in media.rtp_payloads_with_static(&defaults)? {
            let map = candidate.map;
            if !map.encoding_name.eq_ignore_ascii_case("MP2T") {
                continue;
            }
            if map.payload_type > 127 {
                return Err(RtpAdapterError::InvalidMapping {
                    field: "payload_type",
                    payload_type: map.payload_type,
                    clock_rate: map.clock_rate,
                });
            }
            if map.clock_rate != u64::from(MP2T_CLOCK_RATE) {
                return Err(RtpAdapterError::InvalidMapping {
                    field: "clock_rate",
                    payload_type: map.payload_type,
                    clock_rate: map.clock_rate,
                });
            }
            if map.encoding_params.is_some() {
                return Err(RtpAdapterError::InvalidMapping {
                    field: "encoding_params",
                    payload_type: map.payload_type,
                    clock_rate: map.clock_rate,
                });
            }
            if candidate.fmtp.is_some() {
                return Err(RtpAdapterError::InvalidMapping {
                    field: "fmtp",
                    payload_type: map.payload_type,
                    clock_rate: map.clock_rate,
                });
            }
            return Ok(Some(Self {
                map: map.clone(),
                fmtp: None,
            }));
        }
        Ok(None)
    }

    pub fn negotiated(
        codec: impl Into<RtpCodec>,
        payload_type: u8,
        clock_rate: u32,
        channels: Option<u8>,
        fmtp: Option<&str>,
    ) -> RtpAdapterResult<Self> {
        let codec = codec.into();
        let map = RtpMap {
            payload_type,
            encoding_name: codec.as_sdp_name().to_owned(),
            clock_rate: u64::from(clock_rate),
            encoding_params: channels.map(u64::from),
        };
        let fmtp = fmtp.map(|params| FormatParameters {
            fmt: payload_type,
            params: params.to_owned(),
        });
        Self::validate_for(None, &map, fmtp.as_ref(), SdpUse::Negotiated)?;
        Ok(Self { map, fmtp })
    }

    pub fn packetizer(
        &self,
        ssrc: u32,
        mtu: usize,
    ) -> RtpAdapterResult<crate::RtpEgressTrackEngine> {
        crate::RtpEgressTrackEngine::from_sdp(ssrc, &self.map, self.fmtp.as_ref(), mtu)
    }

    /// Validate optional `RED`, `ULPFEC`, and `FlexFEC-03` payload associations declared
    /// in the same SDP media section as `primary_pt`.
    pub fn validate_fec_associations(
        media: &SDPMediaDescription,
        primary_pt: u8,
    ) -> RtpAdapterResult<RtpFecAssociations> {
        let mut out = RtpFecAssociations::default();
        let is_video = matches!(media.media_line.media_type, SDPMediaType::Video);
        let is_audio = matches!(media.media_line.media_type, SDPMediaType::Audio);
        for candidate in media.rtp_payloads()? {
            let map = candidate.map;
            let name = map.encoding_name.as_str();
            if name.eq_ignore_ascii_case("red") {
                if is_video {
                    if map.clock_rate != 90_000 || map.encoding_params.is_some() {
                        return Err(RtpAdapterError::InvalidMapping {
                            field: "red_rtpmap",
                            payload_type: map.payload_type,
                            clock_rate: map.clock_rate,
                        });
                    }
                    out.red_pt = Some(map.payload_type);
                } else if is_audio {
                    if map.clock_rate != 48_000 || map.encoding_params != Some(2) {
                        return Err(RtpAdapterError::InvalidMapping {
                            field: "audio_red_rtpmap",
                            payload_type: map.payload_type,
                            clock_rate: map.clock_rate,
                        });
                    }
                    let Some(fmtp) = candidate.fmtp else {
                        return Err(RtpAdapterError::InvalidMapping {
                            field: "audio_red_fmtp",
                            payload_type: map.payload_type,
                            clock_rate: map.clock_rate,
                        });
                    };
                    let parsed = fmtp.params.parse::<rtp_formats::codec::red::RedFmtp>()?;
                    if parsed.encodings.is_empty()
                        || parsed.encodings.iter().any(|&pt| pt != primary_pt)
                    {
                        return Err(RtpAdapterError::InvalidMapping {
                            field: "audio_red_apt",
                            payload_type: map.payload_type,
                            clock_rate: map.clock_rate,
                        });
                    }
                    out.red_pt = Some(map.payload_type);
                }
            } else if name.eq_ignore_ascii_case("ulpfec") {
                if !is_video || map.clock_rate != 90_000 || map.encoding_params.is_some() {
                    return Err(RtpAdapterError::InvalidMapping {
                        field: "ulpfec_rtpmap",
                        payload_type: map.payload_type,
                        clock_rate: map.clock_rate,
                    });
                }
                out.ulpfec_pt = Some(map.payload_type);
            } else if name.eq_ignore_ascii_case("flexfec-03") {
                if !is_video || map.clock_rate != 90_000 || map.encoding_params.is_some() {
                    return Err(RtpAdapterError::InvalidMapping {
                        field: "flexfec_rtpmap",
                        payload_type: map.payload_type,
                        clock_rate: map.clock_rate,
                    });
                }
                let repair_window_us = match candidate.fmtp {
                    Some(fmtp) => {
                        fmtp.params
                            .parse::<rtp_formats::codec::flexfec::FlexFecFmtp>()?
                            .repair_window_us
                    }
                    None => 200_000,
                };
                out.flexfec = Some((map.payload_type, repair_window_us));
            }
        }
        Ok(out)
    }

    /// Locate a validated RFC 4733 `telephone-event` payload type inside an audio `m=` section.
    pub fn find_telephone_event(media: &SDPMediaDescription) -> Option<(u8, u32)> {
        Self::find_telephone_event_with_fmtp(media).map(|(pt, rate, _)| (pt, rate))
    }

    /// Locate a validated RFC 4733 `telephone-event` payload type, clock rate, and parsed `fmtp`.
    pub fn find_telephone_event_with_fmtp(
        media: &SDPMediaDescription,
    ) -> Option<(
        u8,
        u32,
        Option<rtp_formats::codec::telephone_event::TelephoneEventFmtp>,
    )> {
        if media.media_line.media_type != SDPMediaType::Audio {
            return None;
        }
        let payloads = media.rtp_payloads().ok()?;
        payloads.into_iter().find_map(|candidate| {
            let map = candidate.map;
            if !map
                .encoding_name
                .eq_ignore_ascii_case(iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT)
            {
                return None;
            }
            if map.payload_type > 127 || map.clock_rate == 0 || map.clock_rate > u64::from(u32::MAX)
            {
                return None;
            }
            let parsed_fmtp = match candidate.fmtp {
                Some(fmtp) => Some(
                    <rtp_formats::codec::telephone_event::TelephoneEventFmtp as TextInspect>::parse_text(&fmtp.params)
                        .ok()?,
                ),
                None => None,
            };
            Some((map.payload_type, map.clock_rate as u32, parsed_fmtp))
        })
    }

    pub(crate) fn validate(
        kind: Option<&SDPMediaType>,
        map: &RtpMap,
        fmtp: Option<&FormatParameters>,
    ) -> RtpAdapterResult<(RtpCodec, PreparedPayload)> {
        Self::validate_for(kind, map, fmtp, SdpUse::Declarative)
    }

    fn validate_for(
        kind: Option<&SDPMediaType>,
        map: &RtpMap,
        fmtp: Option<&FormatParameters>,
        usage: SdpUse,
    ) -> RtpAdapterResult<(RtpCodec, PreparedPayload)> {
        // AV2 has no RTP binding. Keep a typed rejection for a known codec
        // while allowing a later, usable PT in the same media section.
        let (name, payload) = match map.encoding_name.parse::<RtpCodec>() {
            Ok(codec) => (
                codec.as_sdp_name(),
                PreparedPayload::parse(codec, kind, map, fmtp, usage)
                    .map(|payload| (codec, payload)),
            ),
            Err(_)
                if map
                    .encoding_name
                    .trim()
                    .eq_ignore_ascii_case(VideoCodecCommon::AV2.get_codec_name()) =>
            {
                (
                    VideoCodecCommon::AV2.get_codec_name(),
                    Err(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2).into()),
                )
            }
            Err(error) => return Err(error.into()),
        };
        payload.ctx(RtpAdapterError::InvalidPayload, |e| {
            frame!(
                "rtp.validate_payload",
                codec = name,
                pt = map.payload_type,
                clock_rate = map.clock_rate
            )
            .with_reason(e.diagnostic())
        })
    }
}

#[derive(Clone, Copy)]
enum SdpUse {
    Declarative,
    Negotiated,
}

/// Validated inputs for a single engine. Consume them without parsing or
/// re-interpreting fmtp a second time in the packetizer or depacketizer.
pub(crate) enum PreparedPayload {
    H264 {
        params: Box<RtpH264Fmtp>,
        config: Option<Box<VideoConfig>>,
    },
    Hevc(Option<Box<VideoConfig>>),
    Vvc(RtpVvcBinding),
    Vp8,
    Vp9,
    Av1,
    Aac {
        params: Box<RtpMpeg4Fmtp>,
        asc: Box<AudioSpecificConfig>,
        format: AudioFormat,
    },
    Opus(OpusConfig),
    FramedAudio(AudioSpec),
    SampleAudio {
        kind: SampleAudioKind,
        clock_rate: u64,
        channels: u8,
    },
}

impl PreparedPayload {
    fn parse(
        codec: RtpCodec,
        kind: Option<&SDPMediaType>,
        map: &RtpMap,
        fmtp: Option<&FormatParameters>,
        usage: SdpUse,
    ) -> RtpAdapterResult<Self> {
        let invalid = |field| RtpAdapterError::InvalidMapping {
            field,
            payload_type: map.payload_type,
            clock_rate: map.clock_rate,
        };
        if map.payload_type > 127
            || fmtp.is_some_and(|f| f.fmt != map.payload_type)
            || (map.payload_type == MPA_AUDIO && codec != RtpCodec::Audio(RtpAudioCodec::Mpa))
            || map.payload_type == MP2T_STATIC_PT
        {
            return Err(invalid("payload_type"));
        }
        if map.clock_rate == 0 || map.clock_rate > u64::from(u32::MAX) {
            return Err(invalid("clock_rate"));
        }
        match codec {
            RtpCodec::Video(video) => {
                if kind.is_some_and(|k| !matches!(k, SDPMediaType::Video)) {
                    return Err(invalid("media_type"));
                }
                if video == RtpVideoCodec::H266 && !is_dynamic_payload_type(map.payload_type) {
                    return Err(invalid("payload_type"));
                }
                if map.clock_rate != u64::from(video.clock_rate()) {
                    return Err(invalid("clock_rate"));
                }
                if map.encoding_params.is_some() {
                    return Err(invalid("encoding_params"));
                }
                Self::video(video, fmtp, usage)
            }
            RtpCodec::Audio(audio) => {
                if kind.is_some_and(|k| !matches!(k, SDPMediaType::Audio)) {
                    return Err(invalid("media_type"));
                }
                if matches!(map.encoding_params, Some(0 | 256..)) {
                    return Err(invalid("channels"));
                }
                match audio {
                    RtpAudioCodec::Mpa | RtpAudioCodec::Ac3 => {
                        let format = if audio == RtpAudioCodec::Mpa {
                            FramedAudio::Mpa
                        } else {
                            FramedAudio::Ac3
                        };
                        if map.payload_type != MPA_AUDIO
                            && !is_dynamic_payload_type(map.payload_type)
                        {
                            return Err(invalid("payload_type"));
                        }
                        if !format.accepts_clock_rate(map.clock_rate) {
                            return Err(invalid("clock_rate"));
                        }
                        if map
                            .encoding_params
                            .is_some_and(|n| format == FramedAudio::Mpa || n > 6)
                        {
                            return Err(invalid("channels"));
                        }
                        let sample_rate = match (format, fmtp) {
                            (FramedAudio::Mpa, Some(f)) => {
                                MpaFmtp::parse_text(&f.params)?.sample_rate
                            }
                            (FramedAudio::Ac3, Some(_)) => return Err(invalid("fmtp")),
                            _ => None,
                        };
                        Ok(Self::FramedAudio(AudioSpec {
                            format,
                            clock_rate: map.clock_rate,
                            max_channels: map.encoding_params.map(|n| n as u8),
                            sample_rate,
                        }))
                    }
                    RtpAudioCodec::Opus => {
                        if map.clock_rate != 48_000 {
                            return Err(invalid("clock_rate"));
                        }
                        if map.encoding_params != Some(2) {
                            return Err(invalid("channels"));
                        }
                        let config = match fmtp {
                            Some(f) => RtpOpusFmtp::try_from(f)?.to_opus_config(),
                            None => OpusConfig::default(),
                        };
                        Ok(Self::Opus(config))
                    }
                    RtpAudioCodec::Pcmu | RtpAudioCodec::Pcma | RtpAudioCodec::G722 => {
                        let (kind, static_pt, max_channels) = match audio {
                            RtpAudioCodec::Pcmu => (SampleAudioKind::Pcmu, PCMU_AUDIO, 2u8),
                            RtpAudioCodec::Pcma => (SampleAudioKind::Pcma, PCMA_AUDIO, 2u8),
                            RtpAudioCodec::G722 => (SampleAudioKind::G722, G722_AUDIO, 1u8),
                            _ => unreachable!(),
                        };
                        if map.payload_type != static_pt
                            && !is_dynamic_payload_type(map.payload_type)
                        {
                            return Err(invalid("payload_type"));
                        }
                        if kind == SampleAudioKind::G722 {
                            if map.clock_rate != 8_000 {
                                return Err(invalid("clock_rate"));
                            }
                        } else if !(8_000..=48_000).contains(&map.clock_rate) {
                            return Err(invalid("clock_rate"));
                        }
                        let channels = match map.encoding_params {
                            None => 1u8,
                            Some(n) if (1..=u64::from(max_channels)).contains(&n) => n as u8,
                            Some(_) => return Err(invalid("channels")),
                        };
                        Ok(Self::SampleAudio {
                            kind,
                            clock_rate: map.clock_rate,
                            channels,
                        })
                    }
                    RtpAudioCodec::Mpeg4Generic => {
                        let f = fmtp.ok_or_else(|| invalid("fmtp"))?;
                        let params = f.params.parse::<RtpMpeg4Fmtp>()?;
                        RtpMpeg4GenericSequencer::validate_parameters(&params)?;
                        let (asc, format) = params.aac_config(map)?;
                        Ok(Self::Aac {
                            params: Box::new(params),
                            asc: Box::new(asc),
                            format,
                        })
                    }
                }
            }
        }
    }

    fn video(
        codec: RtpVideoCodec,
        fmtp: Option<&FormatParameters>,
        usage: SdpUse,
    ) -> RtpAdapterResult<Self> {
        Ok(match codec {
            RtpVideoCodec::H264 => {
                let params = fmtp
                    .map(RtpH264Fmtp::try_from)
                    .transpose()?
                    .unwrap_or_default();
                if params.packetization_mode == Some(PacketizationMode::Interleaved) {
                    return Err(RtpAdapterError::InterleavedH264);
                }
                // In-band discovery is valid for missing sets, never for a broken pair.
                let config = if params
                    .sprop_parameter_sets
                    .as_ref()
                    .is_some_and(|sets| !sets.sps.is_empty() && !sets.pps.is_empty())
                {
                    let config =
                        VideoConfig::from(AvcDecoderConfigurationRecord::try_from(&params)?);
                    config.validate_parameter_sets()?;
                    Some(Box::new(config))
                } else {
                    None
                };
                Self::H264 {
                    params: Box::new(params),
                    config,
                }
            }
            RtpVideoCodec::H265 => {
                let config = match fmtp {
                    Some(f) => f.params.parse::<RtpHevcFmtp>()?.to_video_config()?,
                    None => None,
                };
                Self::Hevc(config.map(|c| Box::new(c.into())))
            }
            RtpVideoCodec::H266 => {
                let params = fmtp
                    .map(|f| f.params.parse::<RtpVvcFmtp>())
                    .transpose()?
                    .unwrap_or_default();
                Self::Vvc(match usage {
                    SdpUse::Declarative => params.declarative_binding()?,
                    SdpUse::Negotiated => params.negotiated_binding()?,
                })
            }
            RtpVideoCodec::Vp8 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpVp8Fmtp>()?;
                }
                Self::Vp8
            }
            RtpVideoCodec::Vp9 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpVp9Fmtp>()?;
                }
                Self::Vp9
            }
            RtpVideoCodec::Av1 => {
                if let Some(f) = fmtp {
                    f.params.parse::<RtpAv1Fmtp>()?;
                }
                Self::Av1
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdp_formats::session::Sdp;

    const HEADER: &str = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";

    #[test]
    fn selection_uses_the_original_format_and_the_actual_equivalent_repeats() {
        use wire_codec::{BitHit, BitPos};

        let input = format!(
            "{HEADER}m=audio 9 RTP/AVP 96\r\na=rtpmap:96 opus/48000/2\r\n\
             m=video 9 RTP/AVP unrelated 128 100 96 96 97\r\n\
             a=rtpmap:100 H264/8000\r\na=rtpmap:96 H264/90000\r\n\
             a=fmtp:96 packetization-mode=1\r\na=control:trackID=3\r\n\
             a=rtpmap:97 VP8/90000\r\na=fmtp:96 packetization-mode=1\r\n\
             a=rtpmap:96 h264/90000\r\n"
        );
        let report = Sdp::inspect_text(&input);
        let sdp = report.parsed.unwrap();
        let (audio, audio_source) = RtpTrackSpec::select_with_source(&sdp.media_description[0])
            .unwrap()
            .unwrap();
        assert_eq!(audio.map.payload_type, 96);
        assert_eq!(audio.map.encoding_name, "opus");
        assert_eq!(audio_source.rtpmap, RtpMapSource::Attribute(0));
        assert_eq!(audio_source.fmtp_index, None);

        let media = &sdp.media_description[1];
        let (video, source) = RtpTrackSpec::select_with_source(media).unwrap().unwrap();
        assert_eq!(video.map.payload_type, 96);
        assert_eq!(video.map.encoding_name, "h264");
        assert_eq!(video.fmtp.as_ref().unwrap().params, "packetization-mode=1");
        assert_eq!(
            source,
            RtpPayloadSource {
                format_index: 3,
                rtpmap: RtpMapSource::Attribute(6),
                fmtp_index: Some(5),
            }
        );
        let RtpMapSource::Attribute(map) = source.rtpmap else {
            panic!()
        };
        let fmtp = source.fmtp_index.unwrap();
        for (path, value) in [
            (format!("media_line.format[{}]", source.format_index), "96"),
            (format!("attributes[{map}].rtpmap.encoding_name"), "h264"),
            (
                format!("attributes[{fmtp}].fmtp.params"),
                "packetization-mode=1",
            ),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("media_description[1].{path}"))
                .unwrap();
            let range = node.span.byte_range();
            assert_eq!(&input[range.clone()], value);
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(range.start)),
                BitHit::Node(node.id)
            );
        }
        let joined = media.rtp_payloads().unwrap();
        assert_eq!(joined.iter().filter(|p| p.source == source).count(), 1);
        assert!(
            matches!(&media.attributes[map], SDPAttribute::RtpMap(m) if std::ptr::eq(m, joined[1].map))
        );
        assert!(
            matches!(&media.attributes[fmtp], SDPAttribute::Fmtp(f) if std::ptr::eq(f, joined[1].fmtp.unwrap()))
        );
        assert_eq!(
            RtpTrackSpec::select(media)
                .unwrap()
                .unwrap()
                .map
                .encoding_name,
            "h264"
        );
    }

    #[test]
    fn implicit_mapping_preserves_its_fmtp_without_inventing_an_attribute() {
        for explicit in [false, true] {
            let map = if explicit {
                "a=rtpmap:0 PCMU/8000/1\r\n"
            } else {
                ""
            };
            let sdp = Sdp::parse(&format!(
                "{HEADER}m=audio 9 RTP/AVP 101 0 8\r\n\
                 a=rtpmap:101 telephone-event/8000\r\na=fmtp:0 x-test=1\r\n{map}"
            ))
            .unwrap();
            let media = &sdp.media_description[0];
            let (spec, source) = RtpTrackSpec::select_with_source(media).unwrap().unwrap();
            assert_eq!(spec.map.payload_type, 0);
            assert_eq!(spec.map.clock_rate, 8_000);
            assert_eq!(spec.map.encoding_params, Some(1));
            assert_eq!(spec.fmtp.as_ref().unwrap().params, "x-test=1");
            let receiver = crate::RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Audio,
                &spec.map,
                spec.fmtp.as_ref(),
                32,
                std::time::Duration::from_millis(20),
            )
            .unwrap();
            let (codec, active) = receiver.primary_mapping();
            assert_eq!(codec, RtpCodec::Audio(RtpAudioCodec::Pcmu));
            assert_eq!(active.payload_type, spec.map.payload_type);
            assert!(receiver.has_pending_initial_config());
            assert_eq!(source.format_index, 1);
            assert_eq!(source.fmtp_index, Some(1));
            assert_eq!(
                source.rtpmap,
                if explicit {
                    RtpMapSource::Attribute(2)
                } else {
                    RtpMapSource::Static
                }
            );
        }
        for (protocol, attr) in [
            ("RTP/SAVPF", ""),
            ("RTP/AVP", "a=rtpmap:0 unknown/8000\r\n"),
        ] {
            let sdp = Sdp::parse(&format!("{HEADER}m=audio 9 {protocol} 0\r\n{attr}")).unwrap();
            assert!(
                RtpTrackSpec::select_with_source(&sdp.media_description[0])
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn payload_conflicts_and_rejected_codecs_never_produce_a_selection() {
        use sdp_formats::errors::SDPError;
        for (attribute, conflict) in [
            ("fmtp", "a=fmtp:97 packetization-mode=0\r\n"),
            ("rtpmap", "a=rtpmap:97 H264/8000\r\n"),
        ] {
            let sdp = Sdp::parse(&format!(
                "{HEADER}m=video 9 RTP/AVP 96 97\r\na=rtpmap:96 VP8/90000\r\n\
                 a=rtpmap:97 H264/90000\r\na=fmtp:97 packetization-mode=1\r\n{conflict}"
            ))
            .unwrap();
            let media = &sdp.media_description[0];
            for error in [
                RtpTrackSpec::select(media).unwrap_err(),
                RtpTrackSpec::select_with_source(media).unwrap_err(),
            ] {
                assert!(
                    matches!(error, RtpAdapterError::Sdp(SDPError::ConflictingPayload {
                    attribute: a, payload_type: 97
                }) if a == attribute)
                );
            }
        }
        let sdp = Sdp::parse(&format!(
            "{HEADER}m=video 9 RTP/AVP 97 96\r\na=rtpmap:96 VP8/48000\r\n\
             a=rtpmap:97 H264/90000\r\na=fmtp:97 packetization-mode=2\r\n"
        ))
        .unwrap();
        let media = &sdp.media_description[0];
        for error in [
            RtpTrackSpec::select(media).unwrap_err(),
            RtpTrackSpec::select_with_source(media).unwrap_err(),
        ] {
            assert!(matches!(error, RtpAdapterError::InvalidPayload(ref e)
                if matches!(yams_diagnostics::find_source::<RtpAdapterError>(e),
                    Some(RtpAdapterError::InterleavedH264))));
        }
    }

    #[test]
    fn only_the_registered_h266_name_selects_vvc_and_av2_has_no_rtp_binding() {
        for name in ["H266", "VVC", "AV2"] {
            for alternative in [false, true] {
                let offers = if alternative { "96 97" } else { "96" };
                let extra = if alternative {
                    "a=rtpmap:97 VP8/90000\r\n"
                } else {
                    ""
                };
                let text = format!(
                    "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                     m=video 9 RTP/AVP {offers}\r\n\
                     a=rtpmap:96 {name}/90000\r\n\
                     a=fmtp:96 sprop-max-don-diff=0\r\n{extra}"
                );
                let sdp = Sdp::reader().read_from(&text).unwrap();
                let media = &sdp.media_description[0];
                let selected = RtpTrackSpec::select(media);
                if name == "H266" {
                    let selected = selected.unwrap().unwrap();
                    assert_eq!(selected.map.payload_type, 96);
                    assert_eq!(selected.map.encoding_name, "H266");
                    assert_eq!(selected.fmtp.unwrap().fmt, 96);
                } else if alternative {
                    let selected = selected.unwrap().unwrap();
                    assert_eq!(selected.map.payload_type, 97);
                    assert_eq!(selected.map.encoding_name, "VP8");
                    assert!(selected.fmtp.is_none());
                } else if name == "AV2" {
                    assert!(matches!(
                        yams_diagnostics::find_source::<RtpError>(&selected.unwrap_err()),
                        Some(RtpError::UnsupportedVideoCodec(VideoCodecCommon::AV2)),
                    ));
                } else {
                    assert!(selected.unwrap().is_none());
                }
            }
        }
    }

    #[test]
    fn shared_ssrc_telephone_events_keep_the_audio_rtp_clock_and_rescale_tones() {
        use crate::engine::RtpEgressTrackEngine;
        use codec_common::audio::G722Config;
        use rtp_formats::codec::telephone_event::DtmfEventPayload;
        use sdp_formats::{
            builder::SdpBuilder,
            session::{SDPConnectionInformation, SDPOrigin, SDPTimeInformation},
        };
        use wire_codec::WireDecode;

        let aac = |asc: &[u8]| AudioConfig::from(AudioSpecificConfig::parse(asc).unwrap());
        for (config, rate) in [
            (aac(&[0x11, 0x90]), 48_000u32),
            (aac(&[0x12, 0x10]), 44_100),
            (AudioConfig::Opus(OpusConfig::default()), 48_000),
            (AudioConfig::G722(G722Config::default()), 8_000),
        ] {
            let audio = RtpMediaParameters::from_audio_config(&config).unwrap();
            let sdp = SdpBuilder::new(
                SDPOrigin {
                    user_name: "-".into(),
                    unicast_address: "127.0.0.1".into(),
                    ..Default::default()
                },
                "dtmf".into(),
                SDPTimeInformation::permanent(),
            )
            .connection_info(SDPConnectionInformation::unicast(
                std::net::Ipv4Addr::LOCALHOST.into(),
            ))
            .media_description(audio.into_rtp_avp_media_with_dtmf())
            .build()
            .unwrap();
            let parsed: Sdp = sdp.to_string().parse().unwrap();
            let media = &parsed.media_description[0];
            let primary = RtpTrackSpec::select(media).unwrap().unwrap();
            let (pt, event_rate, events) =
                RtpTrackSpec::find_telephone_event_with_fmtp(media).unwrap();
            assert_ne!(pt, primary.map.payload_type);
            assert_eq!(primary.map.clock_rate, u64::from(rate));
            assert_eq!(event_rate, rate);
            let mut sender =
                RtpEgressTrackEngine::from_sdp(42, &primary.map, primary.fmtp.as_ref(), 1200)
                    .unwrap()
                    .with_telephone_event_fmtp(pt, event_rate, events)
                    .unwrap();
            let event = media_core::DtmfEventInfo {
                event: 5,
                volume_dbm0: 10,
                duration_ticks: 160,
                clock_rate: 8_000,
                end: false,
            };
            sender.begin_dtmf(event, 0).unwrap();
            let packets = sender.take_transport_batch().unwrap().packets;
            assert_eq!(packets[0].header.payload_type(), pt);
            let tone = DtmfEventPayload::decode_exact(packets[0].payload.clone()).unwrap();
            assert_eq!(u32::from(tone.duration), rate / 50);
        }
    }

    #[test]
    fn validate_fec_associations_checks_red_ulpfec_and_flexfec_constraints() {
        let video_sdp = Sdp::reader()
            .read_from(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                 m=video 9 UDP/TLS/RTP/SAVPF 96 116 117 118\r\n\
                 a=rtpmap:96 H264/90000\r\n\
                 a=rtpmap:116 red/90000\r\n\
                 a=rtpmap:117 ulpfec/90000\r\n\
                 a=rtpmap:118 flexfec-03/90000\r\n\
                 a=fmtp:118 repair-window=200000\r\n",
            )
            .unwrap();
        let assoc =
            RtpTrackSpec::validate_fec_associations(&video_sdp.media_description[0], 96).unwrap();
        assert_eq!(assoc.red_pt, Some(116));
        assert_eq!(assoc.ulpfec_pt, Some(117));
        assert_eq!(assoc.flexfec, Some((118, 200_000)));

        let bad_flex = Sdp::reader()
            .read_from(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                 m=video 9 UDP/TLS/RTP/SAVPF 96 118\r\n\
                 a=rtpmap:96 H264/90000\r\n\
                 a=rtpmap:118 flexfec-03/90000\r\n\
                 a=fmtp:118 repair-window=0\r\n",
            )
            .unwrap();
        assert!(
            RtpTrackSpec::validate_fec_associations(&bad_flex.media_description[0], 96).is_err()
        );

        let audio_sdp = Sdp::reader()
            .read_from(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\n\
                 a=rtpmap:111 opus/48000/2\r\n\
                 a=rtpmap:63 red/48000/2\r\n\
                 a=fmtp:63 111/111\r\n",
            )
            .unwrap();
        let a_assoc =
            RtpTrackSpec::validate_fec_associations(&audio_sdp.media_description[0], 111).unwrap();
        assert_eq!(a_assoc.red_pt, Some(63));

        let bad_apt = Sdp::reader()
            .read_from(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                 m=audio 9 UDP/TLS/RTP/SAVPF 111 63\r\n\
                 a=rtpmap:111 opus/48000/2\r\n\
                 a=rtpmap:63 red/48000/2\r\n\
                 a=fmtp:63 99/99\r\n",
            )
            .unwrap();
        assert!(
            RtpTrackSpec::validate_fec_associations(&bad_apt.media_description[0], 111).is_err()
        );
    }
}
