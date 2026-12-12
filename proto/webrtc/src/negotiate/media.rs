//! Assemble local SDP media sections and their shared BUNDLE transport.

use iana_formats::media_types::SUBTYPE_RTX;
use rand::Rng;
use rtp_formats::{
    codec::rtx::RtxFmtp,
    payload_types::{RtpCodec, RtpVideoCodec},
};
use sdp_formats::{
    attributes::{
        SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension,
        fmtp::FormatParameters, media_direction::MediaDirection, rtpmap::RtpMap,
    },
    session::{
        SDPAddrType, SDPAddress, SDPConnectionInformation, SDPMediaDescription, SDPMediaLine,
        SDPMediaProtocol, SDPMediaType, SDPNetType, SDPOrigin, SDPRangedPort, SDPTimeInformation,
        Sdp,
    },
};
use webrtc_formats::sdp_extension::{
    rfc4585::RtcpFb,
    rfc5576::{Ssrc, SsrcGroup, SsrcGroupSemantics},
    rfc5761::{RtcpMux, RtcpRsize},
    rfc8122::{Fingerprint, Setup, SetupRole},
    rfc8445::{Candidate, IceLite, IceOptions, IcePwd, IceUfrag},
    rfc8830::MsidSemantic,
    rfc8843::{Group, Mid},
    rfc8851::Rid,
};

use super::{
    NegotiatedExtMap, NegotiatedTrack,
    codec::{OPUS_FMTP, default_video_fmtp},
};

pub(super) fn is_inactive(sdp: &Sdp, media: &SDPMediaDescription) -> bool {
    let direction = media
        .attributes
        .iter()
        .chain(&sdp.attributes)
        .find_map(|attr| match attr {
            SDPAttribute::MediaDirection(direction) => Some(direction),
            _ => None,
        });
    matches!(direction, Some(MediaDirection::Inactive))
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
}

impl LocalDescription<'_> {
    pub fn session(
        &self,
        bundle_mids: Vec<String>,
        sections: Vec<SDPMediaDescription>,
        semantic: &MsidSemantic,
    ) -> String {
        let mut attrs = Vec::new();
        if self.ice_lite {
            attrs.push(IceLite.into_attr());
        }
        if self.trickle {
            attrs.push(IceOptions::trickle().into_attr());
        }
        attrs.push(Group::bundle(bundle_mids).into_attr());
        attrs.push(semantic.clone().into_attr());
        build_sdp_root(
            rand::rng().random_range(1_000_000..9_999_999_999),
            attrs,
            sections,
        )
        .to_string()
    }

    fn attributes(
        &self,
        mid: &str,
        extensions: &NegotiatedExtMap,
        direction: MediaDirection,
        include_rids: bool,
    ) -> Vec<SDPAttribute> {
        let mut attrs = vec![
            Mid(mid.to_owned()).into_attr(),
            RtcpMux.into_attr(),
            RtcpRsize.into_attr(),
            IceUfrag(self.ufrag.to_owned()).into_attr(),
            IcePwd(self.pwd.to_owned()).into_attr(),
        ];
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
        codecs: &[RtpVideoCodec],
    ) -> SDPMediaDescription {
        let mut attrs = self.attributes(mid, extensions, MediaDirection::RecvOnly, false);
        let mut formats = Vec::with_capacity(codecs.len() * 2);
        for &codec in codecs {
            let pt = codec.default_payload_type();
            let rtx = codec.default_rtx_payload_type();
            formats.extend([pt.to_string(), rtx.to_string()]);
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
        build_sdp_media_section(SDPMediaType::Video, formats, attrs)
    }

    pub fn media<C: Into<RtpCodec> + Copy>(
        &self,
        track: &NegotiatedTrack<C>,
        direction: MediaDirection,
        extensions: &NegotiatedExtMap,
        bundle_tag: bool,
    ) -> SDPMediaDescription {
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
                    encoding_params: audio_codec.rtp_channels().map(u64::from),
                }));
                let fmtp_params = track.fmtp.clone().unwrap_or_else(|| OPUS_FMTP.to_owned());
                attrs.push(SDPAttribute::Fmtp(FormatParameters {
                    fmt: track.payload_type,
                    params: fmtp_params,
                }));
                if extensions.transport_wide_cc.is_some() {
                    attrs.push(RtcpFb::transport_cc(track.payload_type).into_attr());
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

        let mut media_formats = vec![track.payload_type.to_string()];
        if let Some(rtx) = track.rtx {
            media_formats.push(rtx.payload_type.to_string());
        }

        build_sdp_media_section(media_type, media_formats, attrs)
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

fn build_sdp_media_section(
    media_type: SDPMediaType,
    media_formats: Vec<String>,
    attributes: Vec<SDPAttribute>,
) -> SDPMediaDescription {
    SDPMediaDescription {
        media_line: SDPMediaLine {
            media_type,
            port: SDPRangedPort {
                port: 9,
                range: None,
            },
            protocol: SDPMediaProtocol::Other("UDP/TLS/RTP/SAVPF".to_owned()),
            format: media_formats,
        },
        media_title: None,
        connection_information: vec![SDPConnectionInformation {
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            connection_address: SDPAddress {
                address: "0.0.0.0".to_owned(),
                ttl: None,
                range: None,
            },
        }],
        bandwidth: Vec::new(),
        encryption_key: None,
        attributes,
    }
}

fn build_sdp_root(
    sess_id: u64,
    attributes: Vec<SDPAttribute>,
    media_description: Vec<SDPMediaDescription>,
) -> Sdp {
    Sdp {
        version: 0,
        origin: SDPOrigin {
            user_name: "yams".to_owned(),
            session_id: sess_id,
            session_version: 2,
            net_type: SDPNetType::IN,
            addr_type: SDPAddrType::IP4,
            unicast_address: "127.0.0.1".to_owned(),
        },
        session_name: "-".to_owned(),
        session_information: None,
        uri: None,
        email_address: Vec::new(),
        phone_number: Vec::new(),
        connection_information: None,
        bandwidth_information: Vec::new(),
        time_information: vec![SDPTimeInformation {
            start_time: 0,
            stop_time: 0,
            repeat_times: Vec::new(),
        }],
        encryption_keys: None,
        attributes,
        media_description,
    }
}

pub(super) fn build_rejected_media(
    offer_m: &SDPMediaDescription,
    mid: &str,
) -> SDPMediaDescription {
    let fmt = offer_m
        .media_line
        .format
        .first()
        .cloned()
        .unwrap_or_else(|| "0".to_owned());
    let mut section = build_sdp_media_section(
        offer_m.media_line.media_type.clone(),
        vec![fmt],
        vec![
            Mid(mid.to_owned()).into_attr(),
            SDPAttribute::MediaDirection(MediaDirection::Inactive),
        ],
    );
    section.media_line.port.port = 0;
    section.media_line.protocol = offer_m.media_line.protocol.clone();
    section
}
