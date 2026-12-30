use crate::ingest::flv::FlvSession;
use crate::{MatroskaSession, SampleFraming, index::parameters::ParameterQuery};
mod framing;
mod http;
pub use analyzer_core::inspect::*;
use http::inspect as inspect_http;
mod mp4;

use crate::video::{Bindings, Framing, IndexedUnit};
use dash_formats::mpd::Mpd;
use flv_formats::tag::{FLVTag, flv_tag_body::FLVTagBody};
use hls_formats::playlist::HlsPlaylist;
use moq_formats::{
    loc::{LocHeaderView, LocObjectProperties},
    msf::MsfCatalogDocument,
    transport::messages::{ControlStreamMessage, RequestStreamMessage},
};
use mpegts_formats::{
    M2tsPacket, OpusAudioHeader, PatSection, PesHeader, PmtSection, Ts204Packet, TsPacket,
};
use rtp_formats::{
    codec::{
        framed_audio::MpaPayload,
        h264::packet::RtpH264Packet,
        mp2t::{MP2T_STATIC_PT, Mp2tPayload},
    },
    packet::RtpTrivialPacket,
    payload_types::rtp_payload_type::MPA_AUDIO,
    rtcp::compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
};
use rtsp_formats::{
    interleaved::RtspInterleavedPacket, request::RtspRequest, response::RtspResponse,
};
use sdp_formats::{attributes::extension::SdpExtensionInspector, session::Sdp};
use sframe_formats::SFramePacket;
use stun_formats::message::Message as StunMessage;
use tokio_util::bytes::Bytes;
use turn_formats::channel_data::ChannelData as TurnChannelData;
use webrtc_formats::{
    dcep::{DcepMessage, PPID_DCEP},
    sctp::{SctpChunk, SctpDataChunk, SctpPacket},
    sdp_extension::rfc8841::WebRtcSdpInspector,
};
use wire_codec::{
    InspectReport, InspectTextReader, SyntaxTree, TextCursor, TextInspect, TextInspectWith,
    WireInspect, WireInspectWith, WireSchema,
};
use ws_formats::WsFrame;

use crate::{
    ByteBacking, FrameKind, PayloadKind,
    errors::AnalyzerResult,
    index::parameters::VideoParameters,
    ingest::flv::{FlvConfig, classify_audio_header, classify_video_header},
    model::{AnalysisSession, InspectTarget},
};

impl Inspector for crate::index::SessionIndex {
    fn transport_payload(
        &self,
        target: InspectTarget,
        tree: &SyntaxTree,
    ) -> Option<TransportPayload> {
        http::payload(target, tree)
    }
    fn payload_kind(&self, target: InspectTarget, bytes: &[u8]) -> PayloadKind {
        match crate::HttpPartKind::from_target(target) {
            Some(kind) => kind.wire().payload_kind(bytes),
            None => self.profile(target).payload,
        }
    }

    fn packet_label(&self, packet: &crate::PacketRecord) -> std::borrow::Cow<'static, str> {
        use std::borrow::Cow;
        match packet.protocol.as_str() {
            "ISOBMFF" => Cow::Owned(packet.summary.clone()),
            "FLV-Audio" => Cow::Borrowed("FLV-Audio"),
            "FLV-Video" => Cow::Borrowed("FLV-Video"),
            "FLV-Script" => Cow::Borrowed("FLV-Script"),
            "FLV-Tag" => Cow::Borrowed("FLV-Tag"),
            other => Cow::Owned(other.to_owned()),
        }
    }
    fn profile(&self, target: InspectTarget) -> SyntaxProfile {
        crate::syntax::profile(self.container_configs.video, target)
    }
    fn contextual_unit(
        &self,
        root: &wire_codec::SyntaxNode,
        node: &wire_codec::SyntaxNode,
        enclosing: &[u8],
    ) -> Option<crate::SubUnitKind> {
        if let Some(kind) = crate::audio::contextual_unit(root, node) {
            return Some(kind);
        }
        self.container_configs
            .video
            .contextual(root, node, enclosing)
    }
    fn unit(&self, kind: crate::SubUnitKind) -> UnitProfile {
        crate::syntax::unit(self.container_configs.video, kind)
    }
    fn packet_role(&self, session: &AnalysisSession, p: &crate::PacketRecord) -> RecordRole {
        use crate::Movie;
        if matches!(
            p.inspect_target,
            crate::targets::MATROSKA_RECORD | crate::targets::OGG_PAGE
        ) && let Some(frame) = p.frame_id.and_then(|id| session.frame(id))
        {
            return match frame.kind {
                FrameKind::Config => RecordRole::Configuration,
                FrameKind::Audio => RecordRole::Audio,
                FrameKind::VideoKey | FrameKind::VideoDelta => RecordRole::Video,
                _ => RecordRole::Data,
            };
        }
        if matches!(
            session.mp4_box_type(p.id).as_ref(),
            Some(b"ftyp" | b"styp" | b"moov")
        ) {
            RecordRole::Configuration
        } else {
            self.profile(p.inspect_target).role
        }
    }
    fn expansion(&self, target: InspectTarget) -> Option<&'static dyn NodeExpansion> {
        // A body or chunk may acquire box nodes after a transport packet is opened.
        match target {
            crate::targets::ISOBMFF_BOX => Some(&mp4::BoxExpansion),
            crate::targets::HTTP_BODY
            | crate::targets::HTTP_CHUNK
            | crate::targets::HTTP_CHUNK_DATA
                if self.format == crate::formats::MP4 =>
            {
                Some(&mp4::BoxExpansion)
            }
            _ => None,
        }
    }
    fn inspect(
        &self,
        session: &AnalysisSession,
        target: InspectTarget,
        label: &str,
        backing: ByteBacking,
        frame: Option<crate::FrameId>,
    ) -> AnalyzerResult<InspectView> {
        inspect_builtin(session, target, label, backing, frame)
    }
}
/// Reassembled bytes are supplied by the caller. Match each fragment in
/// order against the immutable source without flattening the entire capture.
fn matches_source(
    session: &AnalysisSession,
    backing: &ByteBacking,
    ranges: &[std::ops::Range<usize>],
) -> bool {
    match backing {
        ByteBacking::StreamSlice {
            outer_range,
            layer_range,
        } => {
            ranges == std::slice::from_ref(layer_range)
                && outer_range.start <= layer_range.start
                && layer_range.end <= outer_range.end
        }
        ByteBacking::Reassembled {
            bytes,
            source_ranges,
        } if !ranges.is_empty() && ranges == source_ranges => {
            let mut remaining = bytes.as_ref();
            for range in ranges {
                let Some((part, rest)) = remaining.split_at_checked(range.len()) else {
                    return false;
                };
                if !session.source.matches_at(range.start, part) {
                    return false;
                }
                remaining = rest;
            }
            remaining.is_empty()
        }
        _ => false,
    }
}

fn inspect_builtin(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    mut backing: ByteBacking,
    frame: Option<crate::FrameId>,
) -> AnalyzerResult<InspectView> {
    let slice = backing.bytes(session)?;
    let bindings = Bindings::from_session(session);
    let media = frame.and_then(|id| session.frame(id));
    let syntax = bindings.inspector(media.map(|f| &f.codec), target);
    let projection = syntax
        .and(media)
        .and_then(|frame| crate::ingest::projected_units(session, frame));
    // A projection's ordering key belongs to the verified unit. A forged
    // fragment list or a failed source cannot borrow another unit's sets.
    let projected = projection.as_ref().and_then(|result| {
        let mut matches = result
            .as_ref()
            .ok()?
            .iter()
            .filter(|unit| unit.target == target && unit.backing == backing);
        let found = matches.next()?;
        matches.next().is_none().then_some(found)
    });
    let indexed = syntax.and_then(|syntax| {
        let trace = syntax.indexed?;
        let frame = media?;
        let id = if projection.is_some() {
            projected?.unit?
        } else {
            let mut matches = frame.sub_units.iter().copied().filter(|&id| {
                session.sub_unit(id).is_some_and(|unit| {
                    unit.inspect_target == target
                        && matches_source(session, &backing, session.unit_ranges(unit))
                })
            });
            let id = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            id
        };
        Some((trace, IndexedUnit::new(session, frame, target, id)?))
    });
    let context = match projection {
        Some(_) => projected
            .map_or(&VideoParameters::Missing, |unit| {
                session.video_parameters(frame, unit.before)
            })
            .into(),
        None if let ByteBacking::StreamSlice { layer_range, .. } = &backing => {
            session.physical_parameters(media, layer_range)
        }
        _ => (&VideoParameters::Missing).into(),
    };
    let parameters = context.current();
    let (raw_bytes, mut tree, mut error_message) = match target {
        target if let Some(syntax) = crate::audio::by_target(target) => {
            let (tree, error) = (syntax.trace)(
                slice.clone(),
                crate::audio::PacketLayout::for_frame(session, frame),
            );
            (slice.clone(), tree, error)
        }
        crate::targets::ID3V2 => {
            from_report(&slice, id3_formats::Id3v2Tag::inspect_bytes(slice.clone()))
        }
        crate::targets::ID3V1 => {
            from_report(&slice, id3_formats::Id3v1Tag::inspect_bytes(slice.clone()))
        }
        crate::targets::FLV_HEADER => from_report(
            &slice,
            flv_formats::file::FileHeader::inspect_bytes(slice.clone()),
        ),
        crate::targets::FLV_PREVIOUS_TAG_SIZE => {
            let expected = match &backing {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.expected_backlink(layer_range.start)
                }
                _ => None,
            }
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                crate::AnalyzerError::InvalidRange("missing FLV back-pointer boundary".to_owned())
            })?;
            from_report(
                &slice,
                flv_formats::file::PreviousTagSize::inspect_bytes_with(slice.clone(), expected),
            )
        }
        crate::targets::FLV_TAG => {
            let context = match &backing {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.flv_config_at(layer_range.start)
                }
                _ => FlvConfig::default(),
            };
            inspect_flv_tag_tree(bindings, &slice, context, parameters)
        }
        crate::targets::ANNEX_B | crate::targets::IVF_HEADER | crate::targets::IVF_FRAME => {
            framing::inspect(session, target, &slice, &backing, frame, parameters)
        }
        _ if let Some(syntax) = syntax => {
            let skip = syntax.prefix.min(slice.len());
            if let ByteBacking::StreamSlice { layer_range, .. } = &mut backing {
                layer_range.start += skip;
            }
            let bytes = slice.slice(skip..);
            let (tree, error) = if let Some((trace, context)) = indexed {
                trace(bytes.clone(), context)
            } else if media.is_none()
                && let Some(trace) = syntax.standalone
            {
                trace(bytes.clone())
            } else {
                (syntax.trace)(bytes.clone(), parameters)
            };
            (bytes, tree, error)
        }
        crate::targets::RTP_PACKET => inspect_rtp_packet(&slice),
        crate::targets::RTP_H264_PACKET => {
            from_report(&slice, RtpH264Packet::inspect_bytes(slice.clone()))
        }
        crate::targets::RTP_RED_PACKET => {
            inspect_rtp_with_child::<rtp_formats::codec::red::RedPacket>(&slice)
        }
        crate::targets::RTP_ULPFEC_PACKET => {
            inspect_rtp_with_child::<rtp_formats::codec::ulpfec::UlpFecPacket>(&slice)
        }
        crate::targets::RTP_FLEXFEC_PACKET => {
            inspect_rtp_with_child::<rtp_formats::codec::flexfec::FlexFecPacket>(&slice)
        }
        crate::targets::RTCP_COMPOUND => from_report(
            &slice,
            RtcpCompoundPacket::inspect_bytes_with(slice.clone(), RtcpValidationMode::ReducedSize),
        ),
        crate::targets::SCTP_PACKET => inspect_sctp_packet(&slice),
        crate::targets::SFRAME_PACKET => {
            from_report(&slice, SFramePacket::inspect_bytes(slice.clone()))
        }
        crate::targets::WS_FRAME => from_report(&slice, WsFrame::inspect_bytes(slice.clone())),
        crate::targets::STUN_MESSAGE => {
            from_report(&slice, StunMessage::inspect_bytes(slice.clone()))
        }
        crate::targets::TURN_CHANNEL_DATA => {
            from_report(&slice, TurnChannelData::inspect_bytes(slice.clone()))
        }
        crate::targets::RTSP_INTERLEAVED => {
            from_report(&slice, RtspInterleavedPacket::inspect_bytes(slice.clone()))
        }
        crate::targets::RTSP_REQUEST => inspect_text_bytes::<RtspRequest>(&slice),
        crate::targets::RTSP_RESPONSE => inspect_text_bytes::<RtspResponse>(&slice),
        crate::targets::SDP_SESSION => inspect_sdp_bytes(&slice),
        crate::targets::TRICKLE_ICE_SDPFRAG => {
            inspect_text_bytes::<webrtc_formats::sdp_extension::rfc8840::TrickleIceSdpFrag>(&slice)
        }
        crate::targets::ISOBMFF_BOX => mp4::inspect_box(session, &backing, &slice),
        crate::targets::OGG_PAGE => {
            from_report(&slice, ogg_formats::Page::inspect_bytes(slice.clone()))
        }
        crate::targets::MATROSKA_RECORD => {
            let limit = if matches!(&backing, ByteBacking::StreamSlice{layer_range,..} if layer_range.start==0)
            {
                matroska_formats::SizeLimit::default()
            } else {
                session
                    .matroska_document()
                    .map(|d| d.size_limit)
                    .unwrap_or_default()
            };
            from_report(
                &slice,
                matroska_formats::Record::inspect_bytes_with(slice.clone(), limit),
            )
        }
        crate::targets::MATROSKA_SAMPLE => {
            if let Some(f) = media
                && let Some(binding) = bindings.get(&f.codec)
            {
                let width = session.sample_nalu_length_size(f.id);
                let (tree, error) = (binding.sample)(
                    slice.clone(),
                    crate::ingest::matroska::video_framing(&f.codec, &slice, width),
                    context,
                );
                (slice.clone(), tree, error)
            } else {
                from_report(&slice, Raw::inspect_bytes(slice.clone()))
            }
        }
        crate::targets::MP4_SAMPLE => mp4::inspect_sample(session, frame, &slice, context),
        crate::targets::MP4_AV2_CONFIG => mp4::inspect_av2_config(session, frame, &slice),
        crate::targets::MPEGTS_PACKET => {
            from_report(&slice, TsPacket::inspect_bytes(slice.clone()))
        }
        crate::targets::M2TS_PACKET => {
            from_report(&slice, M2tsPacket::inspect_bytes(slice.clone()))
        }
        crate::targets::TS204_PACKET => {
            from_report(&slice, Ts204Packet::inspect_bytes(slice.clone()))
        }
        crate::targets::MPEGTS_PAT => from_report(&slice, PatSection::inspect_bytes(slice.clone())),
        crate::targets::MPEGTS_PMT => from_report(
            &slice,
            PmtSection::inspect_bytes_with(slice.clone(), mpegts_formats::VvcProgramCheck),
        ),
        crate::targets::MPEGTS_PES_HEADER => {
            from_report(&slice, PesHeader::inspect_bytes(slice.clone()))
        }
        crate::targets::MPEGTS_OPUS_HEADER => {
            from_report(&slice, OpusAudioHeader::inspect_bytes(slice.clone()))
        }
        crate::targets::RTP_MP2T => from_report(&slice, Mp2tPayload::inspect_bytes(slice.clone())),
        crate::targets::SRT_PACKET => inspect_srt_packet(&slice),
        crate::targets::RIST_GRE => inspect_rist_gre(&slice),
        crate::targets::MOQT_CONTROL => {
            from_report(&slice, ControlStreamMessage::inspect_bytes(slice.clone()))
        }
        crate::targets::MOQT_REQUEST => {
            from_report(&slice, RequestStreamMessage::inspect_bytes(slice.clone()))
        }
        crate::targets::MSF_CATALOG => inspect_text_bytes::<MsfCatalogDocument>(&slice),
        crate::targets::LOC_PROPERTIES => {
            let report = LocObjectProperties::inspect_bytes(slice.clone());
            let result = report
                .parsed
                .and_then(|raw| LocHeaderView::from_object_properties(&raw.properties));
            (slice, report.tree, result.err().map(|e| e.to_string()))
        }
        crate::targets::HLS_PLAYLIST => inspect_text_bytes::<HlsPlaylist>(&slice),
        crate::targets::DASH_MPD => inspect_text_bytes::<Mpd>(&slice),
        crate::targets::SCTE35_SPLICE_INFO => from_report(
            &slice,
            scte35_formats::SpliceInfoSection::inspect_bytes(slice.clone()),
        ),
        crate::targets::WEBVTT_DOCUMENT => {
            inspect_text_bytes::<webvtt_formats::WebVttDocument>(&slice)
        }
        crate::targets::MP4_WEBVTT_SAMPLE => from_report(
            &slice,
            mp4_formats::boxes::subtitle::WebVttSample::inspect_bytes(slice.clone()),
        ),
        crate::targets::MPEG_PS_RECORD => from_report(
            &slice,
            mpegps_formats::PsRecord::inspect_bytes(slice.clone()),
        ),
        crate::targets::SIP_MESSAGE => crate::ingest::mpegps::inspect_sip_bytes(&slice),
        crate::targets::GB28181_SDP => inspect_text_bytes::<sip_formats::Gb28181Sdp>(&slice),
        crate::targets::MANSCDP_XML => inspect_text_bytes::<sip_formats::ManscdpMessage>(&slice),
        crate::targets::RTP_TELEPHONE_EVENT => from_report(
            &slice,
            rtp_formats::codec::telephone_event::DtmfEventPayload::inspect_bytes(slice.clone()),
        ),
        crate::targets::ONVIF_SOAP => {
            inspect_text_bytes::<onvif_formats::SoapResponseEnvelope>(&slice)
        }
        target if let Some(kind) = crate::HttpPartKind::from_target(target) => {
            inspect_http(kind, &slice)
        }
        InspectTarget::RawBytes | InspectTarget::Schema(_) => match &backing {
            ByteBacking::Redacted { .. } => {
                let tree = transcript_tree(&slice);
                (slice, tree, None)
            }
            _ => from_report(&slice, Raw::inspect_bytes(slice.clone())),
        },
    };

    if let Some(frame) = media
        && let Some(binding) = bindings.get(&frame.codec)
        && let Some(mount) = binding.mount
        && (binding.syntax(target).is_some()
            && binding
                .configuration
                .as_ref()
                .is_none_or(|config| config.target != target)
            || crate::syntax::profile(bindings, target).embeds_units)
        && let ByteBacking::StreamSlice { layer_range, .. } = &backing
    {
        let failure = mount(session, frame, layer_range.start, &raw_bytes, &mut tree);
        error_message = error_message.or(failure);
    }

    let mut view = InspectView::new(
        session,
        target,
        label,
        backing,
        raw_bytes,
        tree,
        error_message,
    );
    if let Some(binding) = media.and_then(|f| bindings.get(&f.codec)) {
        view.profile.codec_roots = binding.roots;
    }
    Ok(view)
}
fn inspect_srt_packet(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = srt_formats::SrtPacket::inspect_bytes(slice.clone());
    let Ok(pkt) = &report.parsed else {
        return from_report(slice, report);
    };
    let mut tree = report.tree;
    if let srt_formats::SrtPacket::Data(data) = pkt
        && data.header.encryption == srt_formats::KeySpec::Unencrypted
        && data.payload.len() >= mpegts_formats::TS_PACKET_LEN
        && data.payload[0] == mpegts_formats::TS_SYNC_BYTE
        && let Some(node) = tree.nodes.iter().find(|n| {
            n.name() == "payload" && n.span.byte_range().start >= srt_formats::SRT_HEADER_LEN
        })
    {
        let parent = node.id;
        let shift = node.span.start.byte;
        let (child, err) = trace(Mp2tPayload::inspect_bytes(data.payload.clone()));
        if let Err(graft_err) = tree.try_graft(
            parent,
            wire_codec::Graft::Selected {
                tree: &child,
                roots: &[wire_codec::NodeId(0)],
                byte_shift: shift,
            },
        ) {
            tree.output_budget_exhausted = true;
            return (slice.clone(), tree, Some(graft_err.to_string()));
        }
        return (slice.clone(), tree, err);
    }
    let err = report.parsed.err().map(|e| e.to_string());
    (slice.clone(), tree, err)
}

fn inspect_rist_gre(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = rist_formats::GrePacket::inspect_bytes(slice.clone());
    let Ok(gre) = &report.parsed else {
        return from_report(slice, report);
    };
    let mut tree = report.tree;
    if let Some((_src, _dst, inner)) = gre.split_reduced_overhead()
        && let Some(node) = tree.nodes.iter().find(|n| {
            n.parent == Some(wire_codec::NodeId(0))
                && n.desc == rist_formats::GrePacket::F.payload.descriptor()
        })
    {
        let parent = node.id;
        let shift = node.span.start.byte;
        let (child, err) = if inner
            .get(1)
            .copied()
            .is_some_and(iana_formats::rtp_parameters::is_rfc5761_rtcp_packet_type)
        {
            trace(RtcpCompoundPacket::inspect_bytes_with(
                inner,
                RtcpValidationMode::ReducedSize,
            ))
        } else {
            let (_, rtp_tree, rtp_err) = inspect_rtp_packet(&inner);
            (rtp_tree, rtp_err)
        };
        if let Err(graft_err) = tree.try_graft(
            parent,
            wire_codec::Graft::Selected {
                tree: &child,
                roots: &[wire_codec::NodeId(0)],
                byte_shift: shift,
            },
        ) {
            tree.output_budget_exhausted = true;
            return (slice.clone(), tree, Some(graft_err.to_string()));
        }
        return (slice.clone(), tree, err);
    }
    let err = report.parsed.err().map(|e| e.to_string());
    (slice.clone(), tree, err)
}

fn inspect_rtp_packet(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = RtpTrivialPacket::inspect_bytes(slice.clone());
    let Ok(packet) = &report.parsed else {
        return from_report(slice, report);
    };
    let pt = packet.header.payload_type();
    if pt != MPA_AUDIO && pt != MP2T_STATIC_PT {
        return from_report(slice, report);
    }

    // This is only the physical RTP payload. An access unit spanning multiple
    // packets has its own codec inspection layer.
    let mut tree = report.tree;
    // RFC 8285 extension entries may also have a field named payload.
    let Some(payload) = tree.nodes.iter().find(|node| {
        node.parent == Some(wire_codec::NodeId(0))
            && node.desc == RtpTrivialPacket::F.payload.descriptor()
    }) else {
        return (
            slice.clone(),
            tree,
            Some("RTP payload node unavailable".into()),
        );
    };
    let parent = payload.id;
    let byte_shift = payload.span.start.byte;
    let (child, error) = if pt == MP2T_STATIC_PT {
        trace(Mp2tPayload::inspect_bytes(packet.payload.clone()))
    } else {
        trace(MpaPayload::inspect_bytes(packet.payload.clone()))
    };
    if let Err(err) = tree.try_graft(
        parent,
        wire_codec::Graft::Selected {
            tree: &child,
            roots: &[wire_codec::NodeId(0)],
            byte_shift,
        },
    ) {
        tree.output_budget_exhausted = true;
        return (slice.clone(), tree, Some(err.to_string()));
    }
    (slice.clone(), tree, error)
}

fn inspect_flv_tag_tree(
    bindings: Bindings,
    slice: &Bytes,
    config: FlvConfig,
    parameters: &VideoParameters,
) -> (Bytes, SyntaxTree, Option<String>) {
    let report = FLVTag::inspect_bytes(slice.clone());
    let mut tree = report.tree;
    let tag = match report.parsed {
        Ok(tag) => tag,
        Err(err) => return (slice.clone(), tree, Some(err.to_string())),
    };
    // Empty Bytes need not retain a pointer into the input. Video payloads
    // occupy the remainder of the tag, even after optional ModEx headers.
    let range = match &tag.body_with_filter.body {
        _ if tag.tag_header.filter_enabled => None,
        FLVTagBody::Video { body, .. } if body.is_empty() => Some(slice.len()..slice.len()),
        FLVTagBody::Video { body, .. } | FLVTagBody::Audio { body, .. } if !body.is_empty() => {
            wire_codec::subslice_byte_range(slice, body)
        }
        _ => None,
    };
    let Some(range) = range else {
        return (slice.clone(), tree, None);
    };
    let Some(node) = tree
        .nodes
        .iter()
        .find(|n| n.name() == "payload" && n.span.byte_range() == range)
    else {
        return (slice.clone(), tree, None);
    };
    let parent = node.id;
    if let FLVTagBody::Audio { header, body } = &tag.body_with_filter.body
        && let audio = classify_audio_header(header)
        && audio.kind == FrameKind::Audio
        && let Some(binding) = crate::audio::binding(&audio.codec)
        && let (Some(syntax), Some(framing)) = (binding.sample, binding.framing)
    {
        let error = inspect_tag_frames(&mut tree, parent, range.start, body, syntax, framing);
        return (slice.clone(), tree, error);
    }
    let Some((child, err)) =
        inspect_flv_payload(bindings, tag.body_with_filter.body, config, parameters)
    else {
        return (slice.clone(), tree, None);
    };
    tree.mount_subtree(parent, range.start as u32, child);
    (slice.clone(), tree, err)
}

/// Keep valid prefixes visible even when the adapter rejected a later frame.
/// Boundaries here come from the same WireFrame implementation as demux.
fn inspect_tag_frames(
    tree: &mut SyntaxTree,
    parent: wire_codec::NodeId,
    start: usize,
    body: &Bytes,
    syntax: &crate::audio::Syntax,
    framing: crate::audio::Framing,
) -> Option<String> {
    let mut pos = 0;
    for index in 0..flv_adapter::FlvDemuxState::MAX_AUDIO_FRAMES_PER_TAG {
        let remaining = &body[pos..];
        // On a malformed or short header let the inspector annotate the error
        // at its field. Never search the remaining payload for another syncword.
        let n = match (framing.length)(remaining) {
            Ok(Some(len)) if len > 0 => len.min(remaining.len()),
            _ => remaining.len(),
        };
        let (mut child, error) = (syntax.trace)(body.slice(pos..pos + n), Default::default());
        if let Some(root) = child.nodes.first_mut()
            && (index != 0 || n != body.len())
        {
            root.index = Some(index as u32);
        }
        let shift =
            u32::try_from(start + pos).expect("FLV tag body is bounded by its 24-bit length");
        if let Err(err) = tree.try_graft(
            parent,
            wire_codec::Graft::Selected {
                tree: &child,
                roots: &[wire_codec::NodeId(0)],
                byte_shift: shift,
            },
        ) {
            tree.output_budget_exhausted = true;
            return Some(err.to_string());
        }
        pos += n;
        if error.is_some() || pos == body.len() {
            return error;
        }
    }
    tree.output_budget_exhausted = true;
    Some("FLV audio frame limit exceeded".into())
}

fn trace<T, E: std::fmt::Display>(report: InspectReport<T, E>) -> (SyntaxTree, Option<String>) {
    (report.tree, report.parsed.err().map(|e| e.to_string()))
}

fn inspect_flv_payload(
    bindings: Bindings,
    body: FLVTagBody,
    config: FlvConfig,
    parameters: &VideoParameters,
) -> Option<(SyntaxTree, Option<String>)> {
    Some(match body {
        FLVTagBody::Video { header, body } => {
            let video = classify_video_header(&header, bindings);
            if video.kind == FrameKind::Signaling || (!video.is_seq_hdr && body.is_empty()) {
                return None;
            }
            let binding = bindings.get(&video.codec)?;
            if video.is_seq_hdr {
                (binding.configuration.as_ref()?.trace)(body, parameters)
            } else {
                (binding.sample)(
                    body,
                    Framing::Sample(config.nalu_length_size(binding.common?)),
                    parameters.into(),
                )
            }
        }
        FLVTagBody::Audio { header, body } => {
            let audio = classify_audio_header(&header);
            let binding = crate::audio::binding(&audio.codec)?;
            let syntax = binding.flv_syntax(audio.kind, config.audio_mapping)?;
            (syntax.trace)(
                body,
                binding.flv_layout(config.audio_mapping).unwrap_or_default(),
            )
        }
        _ => return None,
    })
}

fn from_report<T, E: std::fmt::Display>(
    buf: &Bytes,
    report: InspectReport<T, E>,
) -> (Bytes, SyntaxTree, Option<String>) {
    let err = report.parsed.err().map(|e| e.to_string());
    (buf.clone(), report.tree, err)
}

#[derive(WireSchema)]
#[wire(
    name = "redacted_transcript",
    local,
    doc = "Retained text of a signaling message after redaction."
)]
#[wire_transient(start_line, local, doc = "First line of the redacted transcript.")]
#[wire_transient(
    field,
    local,
    doc = "Subsequent retained line, indexed in transcript order."
)]
struct RedactedTranscript;

// Trace the retained UTF-8 text, never parse it as a complete RTSP message.
fn transcript_tree(bytes: &[u8]) -> SyntaxTree {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return SyntaxTree::default();
    };
    let mut reader = InspectTextReader::new_root(RedactedTranscript::SCHEMA.root, text);
    if let Some(line) = reader.next_line() {
        reader.record_str(RedactedTranscript::F.start_line, line);
    }
    let mut index = 0;
    while let Some(line) = reader.next_line() {
        reader.record_str_indexed(RedactedTranscript::F.field, index, line);
        index += 1;
    }
    reader.finish(Ok::<_, std::convert::Infallible>(())).tree
}

fn inspect_rtp_with_child<T: WireInspect>(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>)
where
    T::Error: From<wire_codec::WireCodecError>,
{
    let report = RtpTrivialPacket::inspect_bytes(slice.clone());
    let Ok(packet) = &report.parsed else {
        return from_report(slice, report);
    };
    let mut tree = report.tree;
    let Some(payload) = tree.nodes.iter().find(|node| {
        node.parent == Some(wire_codec::NodeId(0))
            && node.desc == RtpTrivialPacket::F.payload.descriptor()
    }) else {
        return (
            slice.clone(),
            tree,
            Some("RTP payload node unavailable".into()),
        );
    };
    let parent = payload.id;
    let byte_shift = payload.span.start.byte;
    let (child, error) = trace(T::inspect_bytes(packet.payload.clone()));
    if let Err(err) = tree.try_graft(
        parent,
        wire_codec::Graft::Selected {
            tree: &child,
            roots: &[wire_codec::NodeId(0)],
            byte_shift,
        },
    ) {
        tree.output_budget_exhausted = true;
        return (slice.clone(), tree, Some(err.to_string()));
    }
    (slice.clone(), tree, error)
}

fn inspect_sctp_packet(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = SctpPacket::inspect_bytes(slice.clone());
    let Ok(pkt) = &report.parsed else {
        return from_report(slice, report);
    };
    let mut tree = report.tree;
    let mut first_err = None;
    let user_data_nodes: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| n.desc == SctpDataChunk::F.user_data.descriptor())
        .map(|n| (n.id, n.span.start.byte))
        .collect();
    let mut data_idx = 0usize;
    for chunk in &pkt.chunks {
        if let SctpChunk::Data(data) = chunk {
            if let Some(&(parent, byte_shift)) = user_data_nodes.get(data_idx)
                && data.ppid == PPID_DCEP
            {
                let (child, err) = trace(DcepMessage::inspect_bytes(data.user_data.clone()));
                if let Err(graft_err) = tree.try_graft(
                    parent,
                    wire_codec::Graft::Selected {
                        tree: &child,
                        roots: &[wire_codec::NodeId(0)],
                        byte_shift,
                    },
                ) {
                    tree.output_budget_exhausted = true;
                    first_err = first_err.or_else(|| Some(graft_err.to_string()));
                } else {
                    first_err = first_err.or(err);
                }
            }
            data_idx += 1;
        }
    }
    (slice.clone(), tree, first_err)
}

struct CombinedSdpInspector;

impl SdpExtensionInspector for CombinedSdpInspector {
    fn inspect_extension_attr<'a>(
        &self,
        name: &'a str,
        value: Option<&'a str>,
        c: &mut InspectTextReader<'a>,
    ) {
        WebRtcSdpInspector.inspect_extension_attr(name, value, c);
    }

    fn inspect_fmtp_params<'a>(
        &self,
        fmt: u8,
        encoding_name: Option<&str>,
        params: &'a str,
        c: &mut InspectTextReader<'a>,
    ) -> bool {
        rtp_formats::codec::RtpFmtpSdpInspector.inspect_fmtp_params(fmt, encoding_name, params, c)
    }
}

fn inspect_sdp_bytes(buf: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    match std::str::from_utf8(buf) {
        Ok(text) => from_report(buf, Sdp::inspect_text_with(text, &CombinedSdpInspector)),
        Err(err) => (buf.clone(), SyntaxTree::default(), Some(err.to_string())),
    }
}

fn inspect_text_bytes<T: TextInspect>(buf: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    match std::str::from_utf8(buf) {
        Ok(text) => from_report(buf, T::inspect_text(text)),
        Err(err) => (buf.clone(), SyntaxTree::default(), Some(err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntityAnchor, demo};

    #[test]
    fn moqt_projection_keeps_numeric_wire_offsets_and_masks_all_octet_strings() {
        use crate::{WireDirection, ingest::moq::MoqSignaling};
        use wire_codec::{BitCoding, BitHit};

        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let capture =
            |stream, raw| MoqSignaling::capture(stream, raw).into_event(0, 0, WireDirection::Tx);
        let setup = Bytes::from_static(
            b"\xaf\x00\x1e\x01\x08/PRIVATE\x02\x09\x03\x01PRIVATE\x02\x07PRIVATE",
        );
        let subscribe = Bytes::from_static(
            b"\x03\x1e\x00\x01\x07PRIVATE\x07PRIVATE\x01\x03\x09\x03\x01PRIVATE",
        );
        // Non-minimal two-octet alias 1, a counted LARGEST_OBJECT and no ID.
        let ok = Bytes::from_static(b"\x04\x06\x80\x01\x01\x09\x03\x07");
        let goaway = Bytes::from_static(b"\x10\x11\x0fhttps://PRIVATE\x00");
        for (stream_id, raw, name) in [
            (2, setup, "SETUP"),
            (3, goaway.clone(), "GOAWAY"),
            (1, goaway, "GOAWAY"),
            (0, subscribe, "SUBSCRIBE"),
            (0, ok.clone(), "SUBSCRIBE_OK"),
            (
                0,
                Bytes::from_static(b"\x0b\x0a\x02\x01\x07PRIVATE"),
                "PUBLISH_DONE",
            ),
            (
                0,
                Bytes::from_static(b"\x05\x0a\x10\x00\x07PRIVATE"),
                "REQUEST_ERROR",
            ),
        ] {
            let transcript = capture(stream_id, raw.clone());
            assert!(transcript.summary.contains(name), "{name}");
            let masked = transcript
                .redacted_frame()
                .cloned()
                .expect("complete and inspectable frame");
            assert_eq!(masked.len(), raw.len());
            assert!(!masked.windows(7).any(|w| w == b"PRIVATE"));
            if name == "SUBSCRIBE_OK" {
                assert_eq!(masked, raw);
                assert!(transcript.summary.contains(" alias=1"));
                assert!(!transcript.summary.contains(" request="));
            } else if name == "SUBSCRIBE" {
                assert!(transcript.summary.contains(" request=0"));
            }
            let view = inspect_target_bytes(
                &session,
                transcript.inspect_target,
                name,
                ByteBacking::Redacted { bytes: masked },
                None,
            )
            .unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(view.payload_kind, PayloadKind::Binary);
            let length = view.tree.find_by_path("message_length").unwrap();
            assert_eq!(length.coding, BitCoding::Vi64);
            assert_eq!(
                length.span.byte_range().start,
                if name == "SETUP" { 2 } else { 1 }
            );
            assert_eq!(
                view.tree.node_at_bit(length.span.start),
                BitHit::Node(length.id)
            );
            for len in 0..raw.len() {
                assert!(
                    capture(stream_id, raw.slice(..len))
                        .redacted_frame()
                        .is_none()
                );
            }
        }
        // The bidi is not a fallback control stream and old PUBLISH_OK is reserved.
        for (stream_id, raw) in [
            (0, Bytes::from_static(b"\xaf\x00\x00")),
            (2, ok),
            (0, Bytes::from_static(b"\x1e\x01\0")),
            (2, Bytes::from_static(b"\xaf\x00\x00PRIVATE")),
        ] {
            assert!(capture(stream_id, raw).redacted_frame().is_none());
        }
    }

    #[test]
    fn moq_catalog_and_loc_inspect_only_the_recorded_byte_domain() {
        use crate::targets::{LOC_PROPERTIES, MSF_CATALOG};
        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let inspect = |target, raw| {
            inspect_target_bytes(
                &session,
                target,
                "moq",
                ByteBacking::Redacted { bytes: raw },
                None,
            )
            .unwrap()
        };
        let catalog = inspect(
            MSF_CATALOG,
            Bytes::from_static(br#"{"version":"draft-02","tracks":[]}"#),
        );
        assert_eq!(catalog.error_message, None);
        assert_eq!(catalog.payload_kind, PayloadKind::TextUtf8);
        let version = catalog.tree.find_by_path("version").unwrap();
        assert_eq!(
            &catalog.raw_bytes[version.span.byte_range()],
            br#""draft-02""#
        );
        let old = inspect(
            MSF_CATALOG,
            Bytes::from_static(br#"{"version":1,"tracks":[]}"#),
        );
        assert!(old.error_message.is_some());

        // No artificial length prefix. The second property's key delta is 8 and
        // its resolved key is 16. A non-minimal timestamp retains both bytes.
        let bytes = Bytes::from_static(&[8, 0xcf, 0x42, 0x40, 8, 0x80, 1]);
        let loc = inspect(LOC_PROPERTIES, bytes.clone());
        assert_eq!(loc.error_message, None);
        assert_eq!(loc.payload_kind, PayloadKind::Binary);
        let value = loc.tree.find_by_path("properties.entry[1].value").unwrap();
        assert_eq!(value.span.byte_range(), 5..7);
        assert!(
            inspect(LOC_PROPERTIES, bytes.slice(..6))
                .error_message
                .is_some()
        );
        let duplicate = inspect(LOC_PROPERTIES, Bytes::from_static(&[16, 1, 0, 2]));
        assert!(duplicate.error_message.is_some());
    }

    #[test]
    fn unified_flv_tag_inspect_mounts_avcc_nalu_and_sps() {
        let session =
            crate::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let cfg_frame = session
            .frames
            .iter()
            .find(|f| f.kind == crate::FrameKind::Config && f.codec == crate::codecs::AVC)
            .expect("demo.flv has H264 config frame");

        let lineage = session.resolve_lineage(EntityAnchor::Frame(cfg_frame.id));
        let tag_node = &lineage.slots[0].siblings[0];
        let view = inspect_lineage_node(&session, tag_node).expect("unified FLVTag inspect");

        assert_eq!(view.payload_kind, PayloadKind::EbspNal);
        assert!(!view.tree.ebsp_escapes.is_empty());

        let names: Vec<&str> = view
            .tree
            .preorder_ids()
            .into_iter()
            .filter_map(|id| view.tree.get(id).map(|n| n.name()))
            .collect();
        assert!(names.contains(&"flv_tag"));
        assert!(names.contains(&"avc_decoder_configuration_record"));
        assert!(names.contains(&"nalu_bytes"));
        assert!(names.contains(&"header"));
        assert!(names.contains(&"nal_unit_type"));
        assert!(names.contains(&"h264_sps"));
        assert!(names.contains(&"profile_idc"));

        let idr_frame = session
            .frames
            .iter()
            .find(|f| f.kind == crate::FrameKind::VideoKey)
            .expect("demo.flv has H264 IDR frame");
        let idr_lineage = session.resolve_lineage(EntityAnchor::Frame(idr_frame.id));
        let idr_view = inspect_lineage_node(&session, &idr_lineage.slots[0].siblings[0])
            .expect("unified FLVTag IDR inspect");
        let idr_names: Vec<&str> = idr_view
            .tree
            .preorder_ids()
            .into_iter()
            .filter_map(|id| idr_view.tree.get(id).map(|n| n.name()))
            .collect();
        assert!(idr_names.contains(&"avcc_nalu_stream"));
        assert!(idr_names.contains(&"nalu_length"));
        assert!(idr_names.contains(&"nalu"));
    }

    #[test]
    fn inspects_isobmff_box_hls_playlist_and_dash_mpd_syntax_trees() {
        use mp4_formats::{boxes::FileTypeBox, fourcc::FourCC, header::encode_box};

        let ftyp_bytes = encode_box(
            FourCC::FTYP,
            &FileTypeBox {
                major_brand: FourCC::ISOM,
                minor_version: 512,
                compatible_brands: vec![FourCC::ISOM, FourCC::ISO6, FourCC::CMFC],
            },
        )
        .unwrap();

        let hls_text = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.000,\nseg_0.m4s\n";
        let mpd_text = br#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let mut combined = Vec::new();
        let ftyp_range = 0..ftyp_bytes.len();
        combined.extend_from_slice(&ftyp_bytes);
        let hls_start = combined.len();
        combined.extend_from_slice(hls_text);
        let hls_range = hls_start..combined.len();
        let mpd_start = combined.len();
        combined.extend_from_slice(mpd_text);
        let mpd_range = mpd_start..combined.len();

        let session = crate::Inputs::from_assembled(
            crate::ByteSource::from_bytes("inspect_test.bin", Bytes::from(combined)),
            crate::InputFormat::UNKNOWN,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();

        let inspect = |target, label, layer_range: std::ops::Range<usize>| {
            inspect_target_bytes(
                &session,
                target,
                label,
                ByteBacking::StreamSlice {
                    outer_range: layer_range.clone(),
                    layer_range,
                },
                None,
            )
            .unwrap()
        };
        let bmff_view = inspect(crate::targets::ISOBMFF_BOX, "ftyp", ftyp_range);
        assert_eq!(bmff_view.error_message, None);
        assert_eq!(bmff_view.payload_kind, PayloadKind::Binary);
        assert!(bmff_view.tree.nodes.len() > 3);
        assert!(bmff_view.tree.find_by_path("major_brand").is_some());

        let hls_view = inspect(crate::targets::HLS_PLAYLIST, "index.m3u8", hls_range);
        assert_eq!(hls_view.error_message, None);
        assert_eq!(hls_view.payload_kind, PayloadKind::TextUtf8);
        assert!(hls_view.tree.nodes.len() > 3);

        let mpd_view = inspect(crate::targets::DASH_MPD, "manifest.mpd", mpd_range);
        assert_eq!(mpd_view.error_message, None);
        assert_eq!(mpd_view.payload_kind, PayloadKind::TextUtf8);
        assert!(mpd_view.tree.nodes.len() > 3);
    }

    #[test]
    fn rist_inspection_only_demultiplexes_reduced_overhead_payloads() {
        // RV=010 and RIST reduced-overhead encapsulation. The first
        // two and last two second-octet values straddle the mux boundaries.
        for (octet, root, malformed) in [
            (191, "rtp_trivial_packet", false),
            (192, "rtcp_compound_packet", true),
            (223, "rtcp_compound_packet", true),
            (224, "rtp_trivial_packet", false),
        ] {
            let raw = Bytes::from(vec![
                0, 0x10, 0xcc, 0xe0, 0, 0, 0, 0, 0x13, 0x88, 7, 0xb0, 0x80, octet, 0, 1, 0, 0, 0,
                1, 0, 0, 0, 2, 0x47,
            ]);
            let (_, tree, error) = inspect_rist_gre(&raw);
            let payload = tree.find_by_path("payload").unwrap();
            let inner = tree
                .nodes
                .iter()
                .find(|n| n.parent == Some(payload.id))
                .unwrap();
            assert_eq!(inner.name(), root, "second octet {octet}");
            assert_eq!(inner.span.start.byte, 12);
            assert_eq!(error.is_some(), malformed, "second octet {octet}");
        }

        // The same valid RR is opaque behind a Future Nonce Announcement
        // or a reserved VSF protocol, even with plausible UDP ports.
        for (ty, subtype, reduced) in [(0, 0u16, true), (0, 0x8001, false), (1, 0, false)] {
            let mut raw = vec![
                0, 0x10, 0xcc, 0xe0, 0, ty, 0, 0, 0x13, 0x89, 7, 0xb1, 0x80, 201, 0, 1, 0, 0, 0, 2,
            ];
            raw[6..8].copy_from_slice(&subtype.to_be_bytes());
            let (_, tree, error) = inspect_rist_gre(&Bytes::from(raw));
            assert_eq!(error, None);
            let payload = tree.find_by_path("payload").unwrap();
            let inner = tree.nodes.iter().find(|n| n.parent == Some(payload.id));
            assert_eq!(
                inner.map(|n| n.name()),
                reduced.then_some("rtcp_compound_packet")
            );
        }
    }

    #[test]
    fn inspects_compound_and_reduced_size_rtcp_packets() {
        use rtp_formats::rtcp::{
            RtcpPacket, receiver_report::RtcpReceiverReport, sdes::RtcpSourceDescriptionPacket,
        };
        use wire_codec::WireEncode;

        let rr =
            RtcpPacket::ReceiverReport(RtcpReceiverReport::builder().ssrc(0x1234_5678).build());
        let sdes = RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(0x1234_5678, "peer".into())
                .unwrap()
                .build()
                .unwrap(),
        );
        let compound = RtcpCompoundPacket::builder()
            .packet(rr.clone())
            .packet(sdes)
            .build()
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let standalone_rr = RtcpCompoundPacket::builder()
            .packet(rr)
            .build_reduced()
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let mut twcc_plus_rr = vec![
            0x8f, 205, 0x00, 0x05, // V=2, P=0, FMT=15, PT=205, len=5 (24B)
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00, 0x01, 0x00, 0x00,
            0x01, 0x07, 0x20, 0x01, 0x04, 0x00, // internal zero pad byte
        ];
        twcc_plus_rr.extend_from_slice(&standalone_rr);

        for (label, bytes) in [
            ("compound", compound),
            ("standalone_rr", standalone_rr),
            ("twcc_plus_rr", Bytes::from(twcc_plus_rr)),
        ] {
            let range = 0..bytes.len();
            let session = crate::Inputs::from_assembled(
                crate::ByteSource::from_bytes("rtcp_test.bin", bytes),
                crate::InputFormat::UNKNOWN,
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();
            let view = inspect_target_bytes(
                &session,
                crate::targets::RTCP_COMPOUND,
                label,
                ByteBacking::StreamSlice {
                    outer_range: range.clone(),
                    layer_range: range,
                },
                None,
            )
            .unwrap();
            assert_eq!(view.error_message, None, "failed to inspect {label}");
            assert!(
                view.tree.find_by_path("common_header[0]").is_some(),
                "missing common_header[0] for {label}"
            );
        }
    }

    #[test]
    fn inspects_webvtt_scte35_emsg_encrypted_cenc_and_wvtt_mp4_samples() {
        use mp4_adapter::cenc::{CencKey, CencProtectionConfig};
        use mp4_adapter::cmaf::{CmafSegmenter, CmafSegmenterConfig};
        use mp4_formats::{
            boxes::{EventMessageBox, subtitle::WebVttSample},
            fourcc::FourCC,
            header::encode_box,
        };
        use scte35_formats::{SpliceCommand, SpliceInfoSection, SpliceInsert};

        // 1. Standalone WebVTT detection, cue timeline ingest, and TextInspect.
        let vtt = b"WEBVTT\n\nintro\n00:00:01.000 --> 00:00:03.500\nHello world\n";
        let fmt = crate::detect_format(vtt, Some(std::path::Path::new("sub.vtt")));
        assert_eq!(fmt, crate::formats::WEBVTT);
        let vtt_session =
            crate::Inputs::from_bytes("sub.vtt", Bytes::from_static(vtt), None).unwrap();
        assert_eq!(vtt_session.frames.len(), 1);
        assert_eq!(vtt_session.frames[0].dts_ms, 1000);
        assert_eq!(vtt_session.frames[0].duration_ms, Some(2500));
        assert!(!vtt_session.frames[0].is_corrupted);
        let vtt_view = inspect_target_bytes(
            &vtt_session,
            crate::targets::WEBVTT_DOCUMENT,
            "sub.vtt",
            ByteBacking::StreamSlice {
                outer_range: 0..vtt.len(),
                layer_range: 0..vtt.len(),
            },
            None,
        )
        .unwrap();
        assert_eq!(vtt_view.error_message, None);
        assert!(vtt_view.tree.find_by_path("cue[0].payload").is_some());

        // 2. Standalone SCTE-35 target and emsg mount.
        let section = SpliceInfoSection::new(
            0,
            SpliceCommand::SpliceInsert(SpliceInsert {
                splice_event_id: 99,
                event_id_compliance_flag: Some(true),
                out_of_network_indicator: true,
                program_splice_flag: true,
                splice_immediate_flag: true,
                splice_time: None,
                components: Vec::new(),
                break_duration: None,
                unique_program_id: 1,
                avail_num: 1,
                avails_expected: 1,
            }),
        );
        let scte_bytes = section.encode_to_bytes().unwrap();
        let emsg_bytes = encode_box(
            FourCC::EMSG,
            &EventMessageBox {
                full_header: mp4_formats::header::FullBoxHeader::new(1, 0),
                timescale: 1000,
                presentation_time: 2000,
                event_duration: 5000,
                id: 99,
                scheme_id_uri: scte35_formats::SCTE35_SCHEME_ID_URI.to_owned(),
                value: "1".to_owned(),
                message_data: scte_bytes.clone(),
            },
        )
        .unwrap();
        let emsg_session = crate::Inputs::from_assembled(
            crate::ByteSource::from_bytes("emsg.mp4", emsg_bytes.clone()),
            crate::formats::MP4,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let emsg_view = inspect_target_bytes(
            &emsg_session,
            crate::targets::ISOBMFF_BOX,
            "emsg",
            ByteBacking::StreamSlice {
                outer_range: 0..emsg_bytes.len(),
                layer_range: 0..emsg_bytes.len(),
            },
            None,
        )
        .unwrap();
        assert_eq!(emsg_view.error_message, None);
        assert!(
            emsg_view
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == "scte35_splice_info_section"),
            "expected mounted SCTE-35 tree inside emsg"
        );
        let scte_session = crate::Inputs::from_assembled(
            crate::ByteSource::from_bytes("scte.bin", scte_bytes.clone()),
            crate::InputFormat::UNKNOWN,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let scte_view = inspect_target_bytes(
            &scte_session,
            crate::targets::SCTE35_SPLICE_INFO,
            "scte35",
            ByteBacking::StreamSlice {
                outer_range: 0..scte_bytes.len(),
                layer_range: 0..scte_bytes.len(),
            },
            None,
        )
        .unwrap();
        assert_eq!(scte_view.error_message, None);
        assert!(scte_view.tree.find_by_path("table_id").is_some());

        // 3. Encrypted CENC fMP4: senc entries visible, sample uses cenc_sample_layout with zero false NALU errors.
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use wire_codec::WireDecode;

        // Real libx264 High profile 128x96 H.264 fixture (matching codec/h264/src/picture.rs).
        const SPS: &[u8] = &[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD3, 0x08, 0x36, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00,
            0x04, 0x00, 0x00, 0x03, 0x00, 0xC8, 0x3C, 0x48, 0x94, 0xE0,
        ];
        const PPS: &[u8] = &[0x68, 0xEA, 0xA3, 0xCB, 0x22, 0xC0];
        const IDR: &[u8] = &[
            0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF,
        ];
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let key = CencKey::new([0x11; 16], [0x22; 16]);
        let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
            min_segment_duration_ns: 0,
            part_target_duration_ns: 1_000_000_000,
            ..Default::default()
        })
        .unwrap()
        .with_cenc(CencProtectionConfig::cenc(key))
        .unwrap();
        assert!(
            seg.push_frame(&media_core::MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            })
            .unwrap()
            .is_empty()
        );
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
        let mut events = Vec::new();
        events.extend(
            seg.push_frame(&media_core::MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr],
                },
            })
            .unwrap(),
        );
        events.extend(seg.finish().unwrap());
        let mut enc_bytes = Vec::new();
        for ev in events {
            match ev {
                mp4_adapter::cmaf::CmafEvent::Init(i) => enc_bytes.extend_from_slice(&i.bytes),
                mp4_adapter::cmaf::CmafEvent::Segment(s) => enc_bytes.extend_from_slice(&s.bytes),
                _ => {}
            }
        }
        let enc_session =
            crate::Inputs::from_bytes("enc.mp4", Bytes::from(enc_bytes), None).unwrap();
        assert!(!enc_session.frames.is_empty());
        let enc_sample = &enc_session.frames[0];
        assert!(!enc_sample.is_corrupted);
        let sample_lineage = enc_session.resolve_lineage(EntityAnchor::Frame(enc_sample.id));
        let sample_view =
            inspect_lineage_node(&enc_session, sample_lineage.active_node().unwrap()).unwrap();
        assert_eq!(sample_view.error_message, None);
        assert!(
            sample_view
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == "cenc_sample_layout"),
            "expected cenc_sample_layout node"
        );
        let sample_field = |name: &str| {
            sample_view
                .tree
                .nodes
                .iter()
                .find(|n| n.name() == name)
                .unwrap()
                .semantics()
        };
        let scheme = sample_field("scheme");
        assert_eq!(scheme.value.unwrap().label, "cenc");
        let schemes = scheme.field.semantics.values.unwrap();
        for name in ["cbc1", "cbcs", "cenc", "cens", "sve1"] {
            assert_eq!(schemes.lookup_text(name).unwrap().label, name);
        }
        assert!(schemes.lookup_text("CENC").is_none());
        assert_eq!(
            sample_field("iv").field.semantics.domain,
            Some(wire_codec::ValueDomain::Bytes)
        );
        assert_eq!(
            sample_field("protected_bytes").field.semantics.domain,
            Some(wire_codec::ValueDomain::Opaque)
        );
        assert_eq!(
            sample_field("sample_data").field.semantics.domain,
            Some(wire_codec::ValueDomain::Contextual)
        );
        assert_eq!(
            scheme
                .refs()
                .map(|r| (r.spec, r.clause))
                .collect::<Vec<_>>(),
            [
                (&media_standards::ISO_23001_7_2023, Some("10")),
                (&media_standards::ISO_14496_12_2026, Some("13.4.6.3")),
            ]
        );
        assert!(
            sample_field("iv")
                .refs()
                .any(|r| r.spec == &media_standards::ISO_23001_7_2023 && r.clause == Some("8.2"))
        );
        assert!(
            sample_field("protected_bytes")
                .refs()
                .any(|r| r.spec == &media_standards::ISO_23001_7_2023 && r.clause == Some("7.2"))
        );
        let moof_pkt = enc_session
            .packets
            .iter()
            .find(|p| p.summary.contains("moof"))
            .expect("expected moof packet");
        let moof_lineage = enc_session.resolve_lineage(EntityAnchor::Packet(moof_pkt.id));
        let moof_view =
            inspect_lineage_node(&enc_session, moof_lineage.active_node().unwrap()).unwrap();
        assert_eq!(moof_view.error_message, None);
        assert!(
            moof_view.tree.nodes.iter().any(|n| n.name() == "iv"),
            "expected enriched senc iv node inside moof"
        );

        // 4. WebVTT MP4 sample target inspection.
        let wvtt_bytes = WebVttSample::cue(Some("c1".into()), None, "Caption text")
            .encode_to_bytes()
            .unwrap();
        let wvtt_session = crate::Inputs::from_assembled(
            crate::ByteSource::from_bytes("wvtt.bin", wvtt_bytes.clone()),
            crate::InputFormat::UNKNOWN,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .unwrap();
        let wvtt_view = inspect_target_bytes(
            &wvtt_session,
            crate::targets::MP4_WEBVTT_SAMPLE,
            "wvtt",
            ByteBacking::StreamSlice {
                outer_range: 0..wvtt_bytes.len(),
                layer_range: 0..wvtt_bytes.len(),
            },
            None,
        )
        .unwrap();
        assert_eq!(wvtt_view.error_message, None);
        assert!(
            wvtt_view.tree.nodes.iter().any(|n| n.name() == "payload"),
            "expected payload node in WebVttSample"
        );
    }

    #[test]
    fn inspects_sctp_dcep_sframe_ws_sdp_and_flexfec_trees() {
        use rtp_formats::{
            codec::flexfec::generate_flexfec,
            header::{PayloadType, RtpHeaderBuilder},
        };
        use webrtc_formats::{
            dcep::{DataChannelOpen, DcepChannelType},
            sctp::SctpInitChunk,
        };
        use wire_codec::{BitHit, BitPos, WireEncode};

        let make_session = |bytes: Bytes| {
            crate::Inputs::from_assembled(
                crate::ByteSource::from_bytes("ext_test.bin", bytes),
                crate::InputFormat::UNKNOWN,
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .unwrap()
        };
        let inspect = |target, label, bytes: Bytes| {
            let range = 0..bytes.len();
            let sess = make_session(bytes);
            inspect_target_bytes(
                &sess,
                target,
                label,
                ByteBacking::StreamSlice {
                    outer_range: range.clone(),
                    layer_range: range,
                },
                None,
            )
            .unwrap()
        };

        // SCTP + grafted DCEP Open
        let open_bytes = DcepMessage::Open(DataChannelOpen {
            channel_type: DcepChannelType::Reliable,
            priority: 256,
            reliability_parameter: 0,
            label: "meta".into(),
            protocol: "json".into(),
        })
        .encode_to_bytes()
        .unwrap();
        let sctp_raw = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: 0x1122_3344,
            checksum: 0,
            chunks: vec![SctpChunk::Data(SctpDataChunk {
                unordered: false,
                beginning: true,
                ending: true,
                tsn: 1,
                stream_id: 0,
                stream_seq: 0,
                ppid: PPID_DCEP,
                user_data: open_bytes,
            })],
        }
        .encode_with_checksum()
        .unwrap();
        let sctp_view = inspect(crate::targets::SCTP_PACKET, "sctp", sctp_raw);
        assert_eq!(sctp_view.error_message, None);
        assert!(
            sctp_view
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == "open" || n.name() == "label")
        );

        // SCTP INIT cookie redaction check
        let init_raw = SctpPacket {
            src_port: 5000,
            dst_port: 5000,
            verification_tag: 0,
            checksum: 0,
            chunks: vec![SctpChunk::Init(SctpInitChunk {
                initiate_tag: 7,
                a_rwnd: 65535,
                num_outbound_streams: 16,
                num_inbound_streams: 16,
                initial_tsn: 42,
                params: vec![webrtc_formats::sctp::SctpInitParam::StateCookie(
                    webrtc_formats::sctp::RedactedCookie(Bytes::from_static(
                        b"SUPER_SECRET_COOKIE",
                    )),
                )],
            })],
        }
        .encode_with_checksum()
        .unwrap();
        let init_view = inspect(crate::targets::SCTP_PACKET, "sctp-init", init_raw);
        assert!(!format!("{:?}", init_view.tree).contains("SUPER_SECRET_COOKIE"));

        // SFrame packet inspect + header bit spans
        let sframe_raw = Bytes::from_static(&[0x92, 0x01, 0x02, 0xDE, 0xAD, 0xBE, 0xEF]);
        let sf_view = inspect(crate::targets::SFRAME_PACKET, "sframe", sframe_raw);
        assert_eq!(sf_view.error_message, None);
        assert!(
            sf_view
                .tree
                .find_by_path("config_byte.x_extended_kid")
                .is_some()
        );

        // WS frame mask key redaction + bit hit
        let ws_raw = WsFrame::new(
            true,
            ws_formats::WsOpcode::Binary,
            Bytes::from_static(b"FLV"),
            Some([0x12, 0x34, 0x56, 0x78]),
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        let ws_view = inspect(crate::targets::WS_FRAME, "ws", ws_raw);
        assert_eq!(ws_view.error_message, None);
        assert!(!format!("{:?}", ws_view.tree).contains("12345678"));
        let fin_id = ws_view.tree.find_by_path("header.byte0.fin").unwrap().id;
        assert_eq!(
            ws_view.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(fin_id)
        );

        // Combined SDP inspector expands both RFC 8841 sctp-port and flexfec-03 fmtp.
        let sdp = concat!(
            "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 96 118\r\nc=IN IP4 0.0.0.0\r\n",
            "a=rtpmap:96 H264/90000\r\na=rtpmap:118 flexfec-03/90000\r\n",
            "a=fmtp:118 repair-window=200000\r\n",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\nc=IN IP4 0.0.0.0\r\n",
            "a=sctp-port:5000\r\na=max-message-size:65536\r\n",
        );
        let sdp_view = inspect(
            crate::targets::SDP_SESSION,
            "sdp",
            Bytes::from_static(sdp.as_bytes()),
        );
        assert_eq!(sdp_view.error_message, None);
        let sdp_names: Vec<&str> = sdp_view
            .tree
            .preorder_ids()
            .into_iter()
            .filter_map(|id| sdp_view.tree.get(id).map(|n| n.name()))
            .collect();
        assert!(sdp_names.contains(&"sdp_sctp_port"), "{sdp_names:?}");
        assert!(sdp_names.contains(&"repair_window_us"), "{sdp_names:?}");

        // RTP + grafted FlexFEC-03
        let p0 = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(96).unwrap())
                .sequence_number(10)
                .timestamp(90_000)
                .ssrc(0x5555)
                .build(),
            Bytes::from_static(b"hello"),
        );
        let fec = generate_flexfec(0x5555, &[&p0]).unwrap();
        let fec_rtp = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(118).unwrap())
                .sequence_number(1)
                .timestamp(90_000)
                .ssrc(0x6666)
                .build(),
            fec.encode_to_bytes().unwrap(),
        )
        .encode_to_bytes()
        .unwrap();
        let fec_view = inspect(crate::targets::RTP_FLEXFEC_PACKET, "flexfec", fec_rtp);
        assert_eq!(fec_view.error_message, None);
        assert!(fec_view.tree.nodes.iter().any(|n| n.name() == "sn_base"));
    }
}

#[cfg(test)]
mod http_tests;
