//! Assemble local SDP media sections and their shared BUNDLE transport.

use std::net::Ipv4Addr;

use iana_formats::media_types::{SUBTYPE_FLEXFEC, SUBTYPE_RED, SUBTYPE_RTX, SUBTYPE_ULPFEC};
use rand::Rng;
use rtp_formats::{
    codec::{flexfec::FlexFecFmtp, red::RedFmtp, rtx::RtxFmtp},
    payload_types::{RtpCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{
        SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension,
        fmtp::FormatParameters, media_direction::MediaDirection, rtpmap::RtpMap,
    },
    builder::{SdpBuilder, SdpMediaBuilder},
    errors::{SDPError, SDPResult},
    session::{
        SDPAddrType, SDPConnectionInformation, SDPMediaDescription, SDPMediaProtocol, SDPMediaType,
        SDPNetType, SDPOrigin, SDPTimeInformation, Sdp,
    },
};
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics, WebRtcSsrcExt},
    rfc5761::{RtcpMux, RtcpRsize},
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8445::{Candidate, IceLite, IceOptions, IcePwd, IceUfrag},
    rfc8830::MsidSemantic,
    rfc8841::{MaxMessageSize, SctpPort},
    rfc8843::{Group, Mid},
    rfc8851::Rid,
};

use super::{
    NegotiatedAudioFec, NegotiatedDataChannel, NegotiatedExtMap, NegotiatedSimulcastLayer,
    NegotiatedTrack, NegotiatedVideoFec,
    codec::{AUDIO_CODECS, OPUS_FMTP, VIDEO_CODECS, default_video_fmtp},
};

pub(super) fn direction(sdp: &Sdp, media: &SDPMediaDescription) -> MediaDirection {
    media
        .attributes
        .iter()
        .chain(&sdp.attributes)
        .find_map(|attr| match attr {
            SDPAttribute::MediaDirection(direction) => Some(*direction),
            _ => None,
        })
        .unwrap_or_default()
}

pub(super) fn has_rtcp_rsize(media: &SDPMediaDescription) -> bool {
    media
        .attributes
        .iter()
        .any(|attr| RtcpRsize::try_from_attr(attr).is_ok())
}

pub(super) struct LocalDescription<'a> {
    pub ufrag: &'a str,
    pub pwd: &'a str,
    pub fingerprint: &'a str,
    pub candidates: &'a [Candidate],
    pub cname: String,
    pub setup: SetupRole,
    pub trickle: bool,
    pub ice_lite: bool,
    pub rtcp_rsize: bool,
}

impl LocalDescription<'_> {
    pub fn session(
        &self,
        bundle_mids: Vec<String>,
        sections: Vec<SdpMediaBuilder>,
        semantic: &MsidSemantic,
    ) -> SDPResult<String> {
        let mut session = SdpBuilder::new(
            SDPOrigin {
                user_name: "yams".to_owned(),
                session_id: rand::rng().random_range(1_000_000..9_999_999_999),
                session_version: 2,
                net_type: SDPNetType::IN,
                addr_type: SDPAddrType::IP4,
                unicast_address: Ipv4Addr::LOCALHOST.to_string(),
            },
            "-".to_owned(),
            SDPTimeInformation::permanent(),
        );
        if self.ice_lite {
            session = session.attribute_extension(IceLite);
        }
        if self.trickle {
            session = session.attribute_extension(IceOptions::trickle());
        }
        session = session
            .attribute_extension(Group::bundle(bundle_mids))
            .attribute_extension(semantic.clone());
        for section in sections {
            session = session.media_description(section);
        }
        Ok(session.build()?.to_string())
    }

    fn attributes(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        direction: MediaDirection,
        include_rids: bool,
    ) -> Vec<SDPAttribute> {
        let mut attrs = vec![Mid(mid.to_owned()).into_attr(), RtcpMux.into_attr()];
        if self.rtcp_rsize {
            attrs.push(RtcpRsize.into_attr());
        }
        attrs.push(IceUfrag(self.ufrag.to_owned()).into_attr());
        attrs.push(IcePwd(self.pwd.to_owned()).into_attr());
        if self.trickle {
            attrs.push(IceOptions::trickle().into_attr());
        }
        attrs.push(Fingerprint::sha256(self.fingerprint).into_attr());
        attrs.push(Setup(self.setup).into_attr());
        extensions.append_to(&mut attrs, include_rids);
        attrs.push(SDPAttribute::MediaDirection(direction));
        attrs
    }

    fn add_candidates(&self, attrs: &mut Vec<SDPAttribute>) {
        for candidate in self.candidates {
            attrs.push(candidate.clone().into_attr());
        }
        if self.ice_lite {
            attrs.push(SDPAttribute::Trivial(SDPTrivialAttribute {
                name: "end-of-candidates".to_owned(),
                value: None,
            }));
        }
    }

    /// A WHEP client advertises all supported codecs in one video m-line.
    pub fn video_offer(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        preferred: RtpVideoCodec,
        video_fec: Option<NegotiatedVideoFec>,
    ) -> SdpMediaBuilder {
        let mut attrs = self.attributes(mid, extensions, MediaDirection::RecvOnly, false);
        let mut section = active_section(SDPMediaType::Video, preferred.default_payload_type());
        for codec in
            std::iter::once(preferred).chain(VIDEO_CODECS.into_iter().filter(|c| *c != preferred))
        {
            let pt = codec.default_payload_type();
            let rtx = codec.default_rtx_payload_type();
            if codec != preferred {
                section = section.media_format(pt.to_string());
            }
            section = section.media_format(rtx.to_string());
            add_video_codec(
                &mut attrs,
                codec,
                pt,
                default_video_fmtp(codec),
                Some((rtx, None)),
                extensions.transport_wide_cc.is_some(),
            );
        }
        self.add_candidates(&mut attrs);
        let section = attrs.into_iter().fold(section, SdpMediaBuilder::attribute);
        if let Some(vf) = video_fec {
            append_video_fec(section, 0, &[], &self.cname, false, vf)
        } else {
            section
        }
    }

    /// A WHEP client advertises all supported audio codecs (`Opus`, `PCMU`, `PCMA`, `G722`)
    /// plus RFC 4733 `telephone-event/8000` in one audio m-line.
    pub fn audio_offer(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        preferred: rtp_formats::payload_types::RtpAudioCodec,
        audio_fec: Option<NegotiatedAudioFec>,
    ) -> SdpMediaBuilder {
        let mut attrs = self.attributes(mid, extensions, MediaDirection::RecvOnly, false);
        let mut section = active_section(SDPMediaType::Audio, preferred.default_payload_type());
        for codec in
            std::iter::once(preferred).chain(AUDIO_CODECS.into_iter().filter(|c| *c != preferred))
        {
            let pt = codec.default_payload_type();
            if codec != preferred {
                section = section.media_format(pt.to_string());
            }
            attrs.push(SDPAttribute::RtpMap(RtpMap {
                payload_type: pt,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: u64::from(codec.default_clock_rate()),
                encoding_params: codec.rtp_channels().map(u64::from),
            }));
            if codec == rtp_formats::payload_types::RtpAudioCodec::Opus {
                attrs.push(SDPAttribute::Fmtp(FormatParameters {
                    fmt: pt,
                    params: OPUS_FMTP.to_owned(),
                }));
            }
            if extensions.transport_wide_cc.is_some() {
                attrs.push(RtcpFb::transport_cc(pt).into_attr());
            }
        }
        let dtmf_pt = rtp_formats::payload_types::rtp_payload_type::TELEPHONE_EVENT_AUDIO;
        section = section.media_format(dtmf_pt.to_string());
        attrs.push(SDPAttribute::RtpMap(RtpMap {
            payload_type: dtmf_pt,
            encoding_name: iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT.to_owned(),
            clock_rate: 8_000,
            encoding_params: None,
        }));
        attrs.push(SDPAttribute::Fmtp(FormatParameters {
            fmt: dtmf_pt,
            params: rtp_formats::codec::telephone_event::TelephoneEventFmtp::DEFAULT_DTMF
                .to_owned(),
        }));
        self.add_candidates(&mut attrs);
        let mut section = attrs.into_iter().fold(section, SdpMediaBuilder::attribute);
        if let Some(af) = audio_fec {
            let opus_pt = rtp_formats::payload_types::RtpAudioCodec::Opus.default_payload_type();
            let red_fmtp = RedFmtp {
                encodings: vec![opus_pt, opus_pt],
            };
            section = section
                .media_format(af.red_pt.to_string())
                .attribute(SDPAttribute::RtpMap(RtpMap {
                    payload_type: af.red_pt,
                    encoding_name: SUBTYPE_RED.to_owned(),
                    clock_rate: u64::from(
                        rtp_formats::payload_types::RtpAudioCodec::Opus.default_clock_rate(),
                    ),
                    encoding_params: Some(2),
                }))
                .attribute(SDPAttribute::Fmtp(FormatParameters {
                    fmt: af.red_pt,
                    params: red_fmtp.to_string(),
                }));
        }
        section
    }

    pub fn media<C: Into<RtpCodec> + Copy>(
        &self,
        track: &NegotiatedTrack<C>,
        direction: MediaDirection,
        extensions: &NegotiatedExtMap,
        bundle_tag: bool,
    ) -> SdpMediaBuilder {
        let sending = matches!(direction, MediaDirection::SendOnly);
        let codec: RtpCodec = track.codec.into();
        let include_rids =
            matches!(codec, RtpCodec::Video(_)) && (!sending || !track.rids.is_empty());
        let mut attrs = self.attributes(&track.mid, extensions, direction, include_rids);
        let media_type = match codec {
            RtpCodec::Video(codec) => {
                add_video_codec(
                    &mut attrs,
                    codec,
                    track.payload_type,
                    track.fmtp.clone(),
                    track.rtx.map(|rtx| (rtx.payload_type, rtx.rtx_time_ms)),
                    extensions.transport_wide_cc.is_some(),
                );
                if !sending {
                    for rid in &track.rids {
                        attrs.push(Rid::recv(&rid.id).into_attr());
                    }
                    if let Some(ref sc) = track.simulcast {
                        attrs.push(sc.flipped().into_attr());
                    }
                }
                SDPMediaType::Video
            }
            RtpCodec::Audio(audio_codec) => {
                attrs.push(SDPAttribute::RtpMap(RtpMap {
                    payload_type: track.payload_type,
                    encoding_name: audio_codec.as_sdp_name().to_owned(),
                    clock_rate: u64::from(track.clock_rate),
                    encoding_params: track
                        .channels
                        .or_else(|| audio_codec.rtp_channels())
                        .map(u64::from),
                }));
                let fmtp_params = match (audio_codec, track.fmtp.as_deref()) {
                    (_, Some(params)) if !params.trim().is_empty() => Some(params.to_owned()),
                    (rtp_formats::payload_types::RtpAudioCodec::Opus, _) => {
                        Some(OPUS_FMTP.to_owned())
                    }
                    _ => None,
                };
                if let Some(params) = fmtp_params {
                    attrs.push(SDPAttribute::Fmtp(FormatParameters {
                        fmt: track.payload_type,
                        params,
                    }));
                }
                if extensions.transport_wide_cc.is_some() {
                    attrs.push(RtcpFb::transport_cc(track.payload_type).into_attr());
                }
                if let Some(te) = track.telephone_event {
                    attrs.push(SDPAttribute::RtpMap(RtpMap {
                        payload_type: te.payload_type,
                        encoding_name: iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT
                            .to_owned(),
                        clock_rate: u64::from(te.clock_rate),
                        encoding_params: None,
                    }));
                    attrs.push(SDPAttribute::Fmtp(FormatParameters {
                        fmt: te.payload_type,
                        params:
                            rtp_formats::codec::telephone_event::TelephoneEventFmtp::DEFAULT_DTMF
                                .to_owned(),
                    }));
                }

                SDPMediaType::Audio
            }
        };
        if sending {
            add_source_attributes(&mut attrs, track, &self.cname);
        }
        if bundle_tag {
            self.add_candidates(&mut attrs);
        }

        let mut section = active_section(media_type, track.payload_type);
        if let Some(rtx) = track.rtx {
            section = section.media_format(rtx.payload_type.to_string());
        }
        if matches!(codec, RtpCodec::Audio(_))
            && let Some(te) = track.telephone_event
        {
            section = section.media_format(te.payload_type.to_string());
        }
        attrs.into_iter().fold(section, SdpMediaBuilder::attribute)
    }

    pub fn media_with_fec<C: Into<RtpCodec> + Copy>(
        &self,
        track: &NegotiatedTrack<C>,
        direction: MediaDirection,
        extensions: &NegotiatedExtMap,
        bundle_tag: bool,
        video_fec: Option<NegotiatedVideoFec>,
        audio_fec: Option<NegotiatedAudioFec>,
    ) -> SdpMediaBuilder {
        let mut section = self.media(track, direction, extensions, bundle_tag);
        let sending = matches!(direction, MediaDirection::SendOnly);
        if let Some(vf) = video_fec {
            section = append_video_fec(
                section,
                track.ssrc,
                &track.simulcast_layers,
                &self.cname,
                sending,
                vf,
            );
        }
        if let Some(af) = audio_fec {
            let red_fmtp = RedFmtp {
                encodings: vec![track.payload_type, track.payload_type],
            };
            section = section
                .media_format(af.red_pt.to_string())
                .attribute(SDPAttribute::RtpMap(RtpMap {
                    payload_type: af.red_pt,
                    encoding_name: SUBTYPE_RED.to_owned(),
                    clock_rate: u64::from(track.clock_rate),
                    encoding_params: Some(2),
                }))
                .attribute(SDPAttribute::Fmtp(FormatParameters {
                    fmt: af.red_pt,
                    params: red_fmtp.to_string(),
                }));
        }
        section
    }

    pub fn datachannel(&self, dc: &NegotiatedDataChannel, bundle_tag: bool) -> SdpMediaBuilder {
        let mut attrs = vec![
            Mid(dc.mid.clone()).into_attr(),
            IceUfrag(self.ufrag.to_owned()).into_attr(),
            IcePwd(self.pwd.to_owned()).into_attr(),
        ];
        if self.trickle {
            attrs.push(IceOptions::trickle().into_attr());
        }
        attrs.push(Fingerprint::sha256(self.fingerprint).into_attr());
        attrs.push(Setup(self.setup).into_attr());
        attrs.push(SctpPort(dc.local_sctp_port).into_attr());
        attrs.push(MaxMessageSize(crate::sctp::DEFAULT_MAX_MESSAGE_SIZE).into_attr());
        if bundle_tag {
            self.add_candidates(&mut attrs);
        }
        let section = SdpMediaBuilder::new(
            SDPMediaType::Application,
            9.into(),
            SDPMediaProtocol::UdpDtlsSctp,
            "webrtc-datachannel".to_owned(),
        )
        .connection(SDPConnectionInformation::unicast(
            Ipv4Addr::UNSPECIFIED.into(),
        ));
        attrs.into_iter().fold(section, SdpMediaBuilder::attribute)
    }
}

fn add_source_attributes<C>(
    attrs: &mut Vec<SDPAttribute>,
    track: &NegotiatedTrack<C>,
    cname: &str,
) {
    for msid in &track.msids {
        attrs.push(msid.clone().into_attr());
    }
    let primary_msid = track.msids.iter().find(|m| !m.is_no_stream());
    let mut source = |ssrc, rtx| {
        if let Some(rtx) = rtx {
            attrs.push(SsrcGroup::fid(ssrc, rtx).into_attr());
        }
        attrs.push(Ssrc::cname(ssrc, cname).into_attr());
        if let Some(msid) = primary_msid
            && let Some(id) = msid.stream_id()
        {
            let binding = match msid.track_id() {
                Some(track_id) => Ssrc::msid(ssrc, id, track_id),
                None => Ssrc::msid_id_only(ssrc, id),
            };
            attrs.push(binding.into_attr());
        }
        if let Some(rtx) = rtx {
            attrs.push(Ssrc::cname(rtx, cname).into_attr());
        }
    };
    if track.simulcast_layers.is_empty() {
        source(track.ssrc, track.rtx.map(|rtx| rtx.ssrc));
        return;
    }
    let mut ssrcs = Vec::new();
    for layer in &track.simulcast_layers {
        if let Some(ssrc) = layer.ssrc {
            source(ssrc, layer.rtx_ssrc);
            ssrcs.push(ssrc);
        }
    }
    if ssrcs.len() >= 2 {
        attrs.push(
            SsrcGroup {
                semantics: SsrcGroupSemantics::Sim,
                ssrcs,
            }
            .into_attr(),
        );
    }
    for rid in &track.rids {
        attrs.push(rid.clone().into_attr());
    }
    if let Some(sc) = &track.simulcast {
        attrs.push(sc.clone().into_attr());
    }
}

fn add_video_codec(
    attrs: &mut Vec<SDPAttribute>,
    codec: RtpVideoCodec,
    pt: u8,
    fmtp: Option<String>,
    rtx: Option<(u8, Option<u32>)>,
    transport_cc: bool,
) {
    attrs.push(SDPAttribute::RtpMap(RtpMap {
        payload_type: pt,
        encoding_name: codec.as_sdp_name().to_owned(),
        clock_rate: codec.clock_rate().into(),
        encoding_params: None,
    }));
    let fmtp = if codec == RtpVideoCodec::H264 {
        fmtp.or_else(|| default_video_fmtp(codec))
    } else {
        fmtp.filter(|s| !s.trim().is_empty())
    };
    if let Some(params) = fmtp {
        attrs.push(SDPAttribute::Fmtp(FormatParameters { fmt: pt, params }));
    }
    attrs.push(RtcpFb::nack(pt).into_attr());
    attrs.push(RtcpFb::nack_pli(pt).into_attr());
    attrs.push(RtcpFb::ccm_fir(pt).into_attr());
    attrs.push(RtcpFb::goog_remb(pt).into_attr());
    if transport_cc {
        attrs.push(RtcpFb::transport_cc(pt).into_attr());
    }
    if let Some((rtx_pt, rtx_time_ms)) = rtx {
        attrs.push(SDPAttribute::RtpMap(RtpMap {
            payload_type: rtx_pt,
            encoding_name: SUBTYPE_RTX.to_owned(),
            clock_rate: codec.clock_rate().into(),
            encoding_params: None,
        }));
        let mut rtx_fmtp = RtxFmtp::new(pt);
        if let Some(ms) = rtx_time_ms {
            rtx_fmtp = rtx_fmtp.with_rtx_time(ms);
        }
        attrs.push(SDPAttribute::Fmtp(FormatParameters {
            fmt: rtx_pt,
            params: rtx_fmtp.to_string(),
        }));
    }
}

fn append_video_fec(
    section: SdpMediaBuilder,
    track_ssrc: u32,
    simulcast_layers: &[NegotiatedSimulcastLayer],
    cname: &str,
    sending: bool,
    vf: NegotiatedVideoFec,
) -> SdpMediaBuilder {
    match vf {
        NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt } => section
            .media_format(red_pt.to_string())
            .media_format(ulpfec_pt.to_string())
            .attribute(SDPAttribute::RtpMap(RtpMap {
                payload_type: red_pt,
                encoding_name: SUBTYPE_RED.to_owned(),
                clock_rate: 90_000,
                encoding_params: None,
            }))
            .attribute(SDPAttribute::RtpMap(RtpMap {
                payload_type: ulpfec_pt,
                encoding_name: SUBTYPE_ULPFEC.to_owned(),
                clock_rate: 90_000,
                encoding_params: None,
            })),
        NegotiatedVideoFec::FlexFec {
            payload_type,
            ssrc,
            repair_window_us,
            ..
        } => {
            let section = section
                .media_format(payload_type.to_string())
                .attribute(SDPAttribute::RtpMap(RtpMap {
                    payload_type,
                    encoding_name: SUBTYPE_FLEXFEC.to_owned(),
                    clock_rate: 90_000,
                    encoding_params: None,
                }))
                .attribute(SDPAttribute::Fmtp(FormatParameters {
                    fmt: payload_type,
                    params: FlexFecFmtp { repair_window_us }.to_string(),
                }));
            if sending {
                if simulcast_layers.len() >= 2 {
                    let mut section = section;
                    for layer in simulcast_layers {
                        if let (Some(primary_ssrc), Some(fec_ssrc)) = (layer.ssrc, layer.fec_ssrc) {
                            section = section
                                .attribute(
                                    SsrcGroup {
                                        semantics: SsrcGroupSemantics::FecFr,
                                        ssrcs: vec![primary_ssrc, fec_ssrc],
                                    }
                                    .into_attr(),
                                )
                                .attribute(Ssrc::cname(fec_ssrc, cname).into_attr());
                        }
                    }
                    section
                } else {
                    section
                        .attribute(
                            SsrcGroup {
                                semantics: SsrcGroupSemantics::FecFr,
                                ssrcs: vec![track_ssrc, ssrc],
                            }
                            .into_attr(),
                        )
                        .attribute(Ssrc::cname(ssrc, cname).into_attr())
                }
            } else {
                section
            }
        }
    }
}

fn active_section(media_type: SDPMediaType, first_payload_type: u8) -> SdpMediaBuilder {
    SdpMediaBuilder::new(
        media_type,
        9.into(),
        SDPMediaProtocol::Other("UDP/TLS/RTP/SAVPF".to_owned()),
        first_payload_type.to_string(),
    )
    .connection(SDPConnectionInformation::unicast(
        Ipv4Addr::UNSPECIFIED.into(),
    ))
}

pub(super) fn build_rejected_media(
    offer_m: &SDPMediaDescription,
    mid: &str,
) -> SDPResult<SdpMediaBuilder> {
    let line = &offer_m.media_line;
    let format = line
        .format
        .first()
        .ok_or(SDPError::SyntaxError("missing offered media format"))?;
    Ok(SdpMediaBuilder::new(
        line.media_type.clone(),
        0.into(),
        line.protocol.clone(),
        format.clone(),
    )
    .connection(SDPConnectionInformation::unicast(
        Ipv4Addr::UNSPECIFIED.into(),
    ))
    .attribute_extension(Mid(mid.to_owned()))
    .attribute(SDPAttribute::MediaDirection(MediaDirection::Inactive)))
}
