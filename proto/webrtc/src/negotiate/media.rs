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
        SDPAttribute, SDPTrivialAttribute,
        extension::SdpAttributeExtension,
        fmtp::FormatParameters,
        media_direction::MediaDirection,
        rtcp::{RtcpMux, RtcpMuxOnly, RtcpRsize},
        rtpmap::RtpMap,
    },
    builder::{SdpBuilder, SdpMediaBuilder},
    errors::{SDPError, SDPResult},
    session::{
        RtpPayload, SDPAddrType, SDPConnectionInformation, SDPMediaDescription, SDPMediaProtocol,
        SDPMediaType, SDPNetType, SDPOrigin, SDPTimeInformation, Sdp,
    },
};
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics, WebRtcSsrcExt},
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8445::{Candidate, IceLite, IceOptions, IcePwd, IceUfrag},
    rfc8830::MsidSemantic,
    rfc8840::IceRestartAttributes,
    rfc8841::{MaxMessageSize, SctpPort},
    rfc8843::{BundleOnly, Group, Mid},
    rfc8851::Rid,
};

use super::{
    NegotiatedAudioFec, NegotiatedDataChannel, NegotiatedExtMap, NegotiatedSimulcastLayer,
    NegotiatedTelephoneEvent, NegotiatedTrack, NegotiatedVideoFec,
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

fn add_telephone_event(attrs: &mut Vec<SDPAttribute>, te: &NegotiatedTelephoneEvent) {
    attrs.push(SDPAttribute::RtpMap(RtpMap {
        payload_type: te.payload_type,
        encoding_name: iana_formats::media_types::SUBTYPE_TELEPHONE_EVENT.to_owned(),
        clock_rate: u64::from(te.clock_rate),
        encoding_params: None,
    }));
    attrs.push(SDPAttribute::Fmtp(FormatParameters {
        fmt: te.payload_type,
        params: te.events.to_string(),
    }));
}

pub(super) fn ice_attributes(trickle: bool, mode: super::IceMode) -> IceRestartAttributes {
    IceRestartAttributes {
        ice_options: trickle.then(IceOptions::trickle),
        ice_lite: mode == super::IceMode::Lite,
        ice_pacing: None,
    }
}

/// RFC 9429 §5.2.1 and RFC 9143 §§7.2–7.3, 10. An initial offer
/// advertises a single transport. In the answer, accepted members use
/// its port without repeating its ICE or DTLS parameters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BundleSection {
    Tagged,
    BundleOnly,
    Member,
}

impl BundleSection {
    pub fn offer(first: bool) -> Self {
        if first {
            Self::Tagged
        } else {
            Self::BundleOnly
        }
    }

    fn port(self) -> u16 {
        // A bundle-only offer is not a rejected answer. Port 9 denotes
        // an ICE transport for which no default address has been chosen.
        match self {
            Self::BundleOnly => 0,
            Self::Tagged | Self::Member => 9,
        }
    }
}

pub(super) struct LocalDescription<'a> {
    pub ufrag: &'a str,
    pub pwd: &'a str,
    pub fingerprint: &'a str,
    pub candidates: &'a [Candidate],
    pub cname: String,
    pub setup: SetupRole,
    pub ice: IceRestartAttributes,
    pub rtcp_rsize: bool,
}

impl LocalDescription<'_> {
    pub fn session(
        &self,
        bundle_mids: Vec<String>,
        sections: Vec<SdpMediaBuilder>,
        semantic: &MsidSemantic,
    ) -> SDPResult<(String, super::LocalIce)> {
        let bundle_tag = bundle_mids
            .first()
            .cloned()
            .ok_or(SDPError::SyntaxError("empty local BUNDLE group"))?;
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
        if self.ice.ice_lite {
            session = session.attribute_extension(IceLite);
        }
        if let Some(options) = &self.ice.ice_options {
            session = session.attribute_extension(options.clone());
        }
        if let Some(pacing) = self.ice.ice_pacing {
            session = session.attribute_extension(pacing);
        }
        session = session
            .attribute_extension(Group::bundle(bundle_mids))
            .attribute_extension(semantic.clone());
        for section in sections {
            session = session.media_description(section);
        }
        Ok((
            session.build()?.to_string(),
            super::LocalIce {
                bundle_tag,
                attributes: self.ice.clone(),
            },
        ))
    }

    fn attributes(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        direction: MediaDirection,
        include_rids: bool,
        section: BundleSection,
    ) -> Vec<SDPAttribute> {
        let mut attrs = vec![Mid(mid.to_owned()).into_attr(), RtcpMux.into_attr()];
        // WHIP §4.4.1 and WHEP-05 §4.6.1 require RTP/RTCP multiplexing.
        // There is no separate RTCP transport for a bundled RTP track.
        attrs.push(RtcpMuxOnly.into_attr());
        if self.rtcp_rsize {
            attrs.push(RtcpRsize.into_attr());
        }
        self.add_transport(&mut attrs, section);
        extensions.append_to(&mut attrs, include_rids);
        attrs.push(SDPAttribute::MediaDirection(direction));
        attrs
    }

    fn add_transport(&self, attrs: &mut Vec<SDPAttribute>, section: BundleSection) {
        match section {
            BundleSection::BundleOnly => {
                attrs.push(BundleOnly.into_attr());
                return;
            }
            BundleSection::Member => return,
            BundleSection::Tagged => {}
        }
        // ice-options, ice-lite and pacing are session attributes.
        attrs.push(IceUfrag(self.ufrag.to_owned()).into_attr());
        attrs.push(IcePwd(self.pwd.to_owned()).into_attr());
        attrs.push(Fingerprint::sha256(self.fingerprint).into_attr());
        attrs.push(Setup(self.setup).into_attr());
        for candidate in self.candidates {
            attrs.push(candidate.clone().into_attr());
        }
        if self.ice.ice_lite {
            attrs.push(SDPAttribute::Trivial(SDPTrivialAttribute {
                name: "end-of-candidates".to_owned(),
                value: None,
            }));
        }
    }

    /// Keep the shared transport reachable even when this specific RTP
    /// kind is not selected. Do not invent a sender, MSID, or source SSRC.
    pub fn inactive_transport(
        &self,
        media_type: SDPMediaType,
        mid: &str,
        payload: RtpPayload<'_>,
    ) -> SdpMediaBuilder {
        let mut attrs = self.attributes(
            mid,
            &NegotiatedExtMap::default(),
            MediaDirection::Inactive,
            false,
            BundleSection::Tagged,
        );
        attrs.push(SDPAttribute::RtpMap(payload.map.clone()));
        if let Some(fmtp) = payload.fmtp {
            attrs.push(SDPAttribute::Fmtp(fmtp.clone()));
        }
        let section = active_section(media_type, payload.map.payload_type, BundleSection::Tagged);
        attrs.into_iter().fold(section, SdpMediaBuilder::attribute)
    }

    /// A WHEP client advertises all supported codecs in one video m-line.
    pub fn video_offer(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        preferred: RtpVideoCodec,
        video_fec: Option<NegotiatedVideoFec>,
    ) -> SdpMediaBuilder {
        let mut attrs = self.attributes(
            mid,
            extensions,
            MediaDirection::RecvOnly,
            false,
            BundleSection::Tagged,
        );
        let mut section = active_section(
            SDPMediaType::Video,
            preferred.default_payload_type(),
            BundleSection::Tagged,
        );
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
        let section = attrs.into_iter().fold(section, SdpMediaBuilder::attribute);
        if let Some(vf) = video_fec {
            append_video_fec(section, 0, &[], &self.cname, false, vf)
        } else {
            section
        }
    }

    /// A WHEP client advertises all supported audio codecs (`Opus`, `PCMU`, `PCMA`, `G722`)
    /// plus RFC 4733 events at each distinct audio clock in the same m-line.
    pub fn audio_offer(
        &self,
        track: &NegotiatedTrack<rtp_formats::payload_types::RtpAudioCodec>,
        extensions: &NegotiatedExtMap,
        audio_fec: Option<NegotiatedAudioFec>,
        placement: BundleSection,
    ) -> SdpMediaBuilder {
        let preferred = track.codec;
        let mut attrs = self.attributes(
            &track.mid,
            extensions,
            MediaDirection::RecvOnly,
            false,
            placement,
        );
        let mut section = active_section(SDPMediaType::Audio, track.payload_type, placement);
        let mut clocks = Vec::new();
        for codec in
            std::iter::once(preferred).chain(AUDIO_CODECS.into_iter().filter(|c| *c != preferred))
        {
            let (pt, rate, channels, fmtp) = if codec == preferred {
                (
                    track.payload_type,
                    track.clock_rate,
                    track.channels,
                    track.fmtp.clone(),
                )
            } else {
                let pt = codec.default_payload_type();
                section = section.media_format(pt.to_string());
                (
                    pt,
                    codec.default_clock_rate(),
                    codec.rtp_channels(),
                    (codec == rtp_formats::payload_types::RtpAudioCodec::Opus)
                        .then(|| OPUS_FMTP.to_owned()),
                )
            };
            if !clocks.contains(&rate) {
                clocks.push(rate);
            }
            attrs.push(SDPAttribute::RtpMap(RtpMap {
                payload_type: pt,
                encoding_name: codec.as_sdp_name().to_owned(),
                clock_rate: u64::from(rate),
                encoding_params: channels.map(u64::from),
            }));
            if let Some(params) = fmtp {
                attrs.push(SDPAttribute::Fmtp(FormatParameters { fmt: pt, params }));
            }
            if extensions.transport_wide_cc.is_some() {
                attrs.push(RtcpFb::transport_cc(pt).into_attr());
            }
        }
        for rate in clocks {
            let te = NegotiatedTelephoneEvent::offer(rate);
            section = section.media_format(te.payload_type.to_string());
            add_telephone_event(&mut attrs, &te);
        }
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
        placement: BundleSection,
    ) -> SdpMediaBuilder {
        let sending = matches!(direction, MediaDirection::SendOnly);
        let codec: RtpCodec = track.codec.into();
        let include_rids =
            matches!(codec, RtpCodec::Video(_)) && (!sending || !track.rids.is_empty());
        let mut attrs = self.attributes(&track.mid, extensions, direction, include_rids, placement);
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
                if let Some(te) = &track.telephone_event {
                    add_telephone_event(&mut attrs, te);
                }

                SDPMediaType::Audio
            }
        };
        if sending {
            add_source_attributes(&mut attrs, track, &self.cname);
        }

        let mut section = active_section(media_type, track.payload_type, placement);
        if let Some(rtx) = track.rtx {
            section = section.media_format(rtx.payload_type.to_string());
        }
        if matches!(codec, RtpCodec::Audio(_))
            && let Some(te) = &track.telephone_event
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
        placement: BundleSection,
        video_fec: Option<NegotiatedVideoFec>,
        audio_fec: Option<NegotiatedAudioFec>,
    ) -> SdpMediaBuilder {
        let mut section = self.media(track, direction, extensions, placement);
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

    pub fn datachannel(
        &self,
        dc: &NegotiatedDataChannel,
        placement: BundleSection,
    ) -> SdpMediaBuilder {
        let mut attrs = vec![Mid(dc.mid.clone()).into_attr()];
        self.add_transport(&mut attrs, placement);
        attrs.push(SctpPort(dc.local_sctp_port).into_attr());
        attrs.push(MaxMessageSize(crate::sctp::DEFAULT_MAX_MESSAGE_SIZE).into_attr());
        let section = SdpMediaBuilder::new(
            SDPMediaType::Application,
            placement.port().into(),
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

fn active_section(
    media_type: SDPMediaType,
    first_payload_type: u8,
    placement: BundleSection,
) -> SdpMediaBuilder {
    SdpMediaBuilder::new(
        media_type,
        placement.port().into(),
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
