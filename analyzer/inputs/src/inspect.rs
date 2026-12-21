use crate::index::parameters::ParameterQuery;
use crate::ingest::flv::FlvSession;
mod framing;
mod http;
pub use analyzer_core::inspect::*;
use http::inspect as inspect_http;
mod mp4;

use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    frame::{Av1FrameContext, Av1FrameHeaderPrefix},
    obu::{Av1Obu, Av1ObuStream, Av1ObuType},
    seq::Av1SequenceHeader,
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, avcc::AvccNaluStream,
    nalu::NalUnit, sps::Sps,
};
use codec_hevc::{
    hvcc::{HevcDecoderConfigurationRecord, HvccNaluStream},
    nalu::HevcNalUnit,
};
use codec_vp8::{
    frame::Vp8Frame,
    vpcc::{VpCodec, VpCodecConfigurationRecord},
};
use codec_vp9::{
    header::Vp9Frame,
    superframe::{Vp9Superframe, Vp9SuperframeIndex},
};
use dash_formats::mpd::Mpd;
use flv_formats::tag::{FLVTag, flv_tag_body::FLVTagBody};
use hls_formats::playlist::HlsPlaylist;
use rtp_formats::{
    codec::{framed_audio::MpaPayload, h264::packet::RtpH264Packet},
    packet::RtpTrivialPacket,
    payload_types::rtp_payload_type::MPA_AUDIO,
    rtcp::compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
};
use rtsp_formats::{
    interleaved::RtspInterleavedPacket, request::RtspRequest, response::RtspResponse,
};
use sdp_formats::session::Sdp;
use stun_formats::message::Message as StunMessage;
use tokio_util::bytes::Bytes;
use turn_formats::channel_data::ChannelData as TurnChannelData;
use wire_codec::{
    InspectReport, InspectTextReader, SyntaxTree, TextCursor, TextInspect, WireDecode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    ByteBacking, CodecKind, FrameKind, PayloadKind,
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
        crate::syntax::profile(target)
    }
    fn contextual_unit(&self, node: &wire_codec::SyntaxNode) -> Option<crate::SubUnitKind> {
        if let Some(binding) = crate::audio::BUILTINS
            .iter()
            .find(|b| b.framing.is_some_and(|grammar| (grammar.contextual)(node)))
        {
            return Some(binding.sample?.kind);
        }
        if node.desc == Vp8Frame::F.compressed_data.descriptor() {
            return Some(crate::units::VP8_FRAME);
        }
        if node.desc == Vp9Frame::F.coded_frame.descriptor() {
            return Some(crate::units::VP9_FRAME);
        }
        let f = &Av1Obu::F;
        let kind = if node.desc == f.frame_payload.descriptor() {
            Av1ObuType::Frame
        } else if node.desc == f.header_payload.descriptor() {
            Av1ObuType::FrameHeader
        } else if node.desc == f.redundant_payload.descriptor() {
            Av1ObuType::RedundantFrameHeader
        } else if node.desc == f.tile_payload.descriptor() {
            Av1ObuType::TileGroup
        } else {
            return None;
        };
        Some(crate::SubUnitKind::Tagged {
            schema: crate::units::AV1_OBU,
            code: kind.as_u8(),
        })
    }
    fn unit(&self, kind: crate::SubUnitKind) -> UnitProfile {
        crate::syntax::unit(kind)
    }
    fn packet_role(&self, session: &AnalysisSession, p: &crate::PacketRecord) -> RecordRole {
        use crate::Movie;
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
            crate::targets::HTTP_BODY | crate::targets::HTTP_CHUNK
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
fn inspect_builtin(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    mut backing: ByteBacking,
    frame: Option<crate::FrameId>,
) -> AnalyzerResult<InspectView> {
    let slice = backing.bytes(session)?;
    let parameters = match (&backing, target) {
        (
            ByteBacking::StreamSlice { layer_range, .. },
            crate::targets::FLV_TAG
            | crate::targets::MP4_SAMPLE
            | crate::targets::ANNEX_B
            | crate::targets::H264_NALU
            | crate::targets::H264_PPS
            | crate::targets::HEVC_NALU,
        ) => session.video_parameters(frame, layer_range.start),
        _ => &VideoParameters::Missing,
    };
    let (raw_bytes, mut tree, mut error_message) = match target {
        target if let Some(syntax) = crate::audio::by_target(target) => {
            let (tree, error) = (syntax.trace)(slice.clone());
            (slice.clone(), tree, error)
        }
        crate::targets::ID3V2 => {
            from_report(&slice, id3_formats::Id3v2Tag::inspect_bytes(slice.clone()))
        }
        crate::targets::ID3V1 => {
            from_report(&slice, id3_formats::Id3v1Tag::inspect_bytes(slice.clone()))
        }
        crate::targets::FLV_HEADER => {
            from_report(&slice, framing::FileHeader::inspect_bytes(slice.clone()))
        }
        crate::targets::FLV_PREVIOUS_TAG_SIZE => framing::previous_size(session, &backing, &slice),
        crate::targets::FLV_TAG => {
            let context = match &backing {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.flv_config_at(layer_range.start)
                }
                _ => FlvConfig::default(),
            };
            inspect_flv_tag_tree(&slice, context, parameters)
        }
        crate::targets::ANNEX_B | crate::targets::IVF_HEADER | crate::targets::IVF_FRAME => {
            framing::inspect(session, target, &slice, frame, parameters)
        }
        crate::targets::VP_CODEC_CONFIG
            if let Some(codec) = frame
                .and_then(|id| session.frame(id))
                .and_then(|f| vp_codec(&f.codec)) =>
        {
            from_report(
                &slice,
                VpCodecConfigurationRecord::inspect_vpcc_flexible(slice.clone(), codec),
            )
        }
        crate::targets::VP_CODEC_CONFIG if slice.len() == 8 => from_report(
            &slice,
            codec_vp8::vpcc::VpCodecConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        crate::targets::VP_CODEC_CONFIG => from_report(
            &slice,
            codec_vp8::vpcc::VpcCFullBox::inspect_bytes(slice.clone()),
        ),
        crate::targets::H264_NALU => from_report(
            &slice,
            NalUnit::inspect_bytes_with(slice.clone(), parameters.avc()),
        ),
        crate::targets::H264_SPS | crate::targets::H264_PPS => {
            // Standalone parameter-set views use body-relative coordinates.
            let skip = NalUnit::HEADER_LEN.min(slice.len());
            if let ByteBacking::StreamSlice { layer_range, .. } = &mut backing {
                layer_range.start += skip;
            }
            let body = slice.slice(skip..);
            if target == crate::targets::H264_SPS {
                from_report(&body, Sps::inspect_bytes(body.clone()))
            } else {
                from_report(&body, parameters.avc().inspect_pps(body.clone()))
            }
        }
        crate::targets::H264_AVCC_CONFIG => from_report(
            &slice,
            AvcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        crate::targets::HEVC_NALU => from_report(
            &slice,
            HevcNalUnit::inspect_bytes_with(slice.clone(), parameters.hevc()),
        ),
        crate::targets::HEVC_HVCC_CONFIG => from_report(
            &slice,
            HevcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        crate::targets::AV1_CONFIG => from_report(
            &slice,
            Av1CodecConfigurationRecord::inspect_checked(slice.clone()),
        ),
        crate::targets::AV1_OBU => from_report(&slice, Av1Obu::inspect_bytes(slice.clone())),
        crate::targets::AV1_SEQUENCE_HEADER => {
            from_report(&slice, Av1SequenceHeader::inspect_bytes(slice.clone()))
        }
        crate::targets::VP8_FRAME => from_report(&slice, Vp8Frame::inspect_bytes(slice.clone())),
        crate::targets::VP9_SUPERFRAME_INDEX => {
            from_report(&slice, Vp9SuperframeIndex::inspect_bytes(slice.clone()))
        }
        crate::targets::VP9_FRAME_HEADER => {
            from_report(&slice, Vp9Superframe::inspect_sample(slice.clone()))
        }
        crate::targets::RTP_PACKET => inspect_rtp_packet(&slice),
        crate::targets::RTP_H264_PACKET => {
            from_report(&slice, RtpH264Packet::inspect_bytes(slice.clone()))
        }
        crate::targets::RTCP_COMPOUND => from_report(
            &slice,
            RtcpCompoundPacket::inspect_bytes_with(slice.clone(), RtcpValidationMode::ReducedSize),
        ),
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
        crate::targets::SDP_SESSION => inspect_text_bytes::<Sdp>(&slice),
        crate::targets::ISOBMFF_BOX => mp4::inspect_box(session, &backing, &slice),
        crate::targets::MP4_SAMPLE => mp4::inspect_sample(session, frame, &slice, parameters),
        crate::targets::HLS_PLAYLIST => inspect_text_bytes::<HlsPlaylist>(&slice),
        crate::targets::DASH_MPD => inspect_text_bytes::<Mpd>(&slice),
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

    if matches!(
        target,
        crate::targets::MP4_SAMPLE
            | crate::targets::IVF_FRAME
            | crate::targets::FLV_TAG
            | crate::targets::AV1_OBU
    ) && let Some(frame) = frame
        .and_then(|id| session.frame(id))
        .filter(|f| f.codec == crate::codecs::AV1)
        && let ByteBacking::StreamSlice { layer_range, .. } = &backing
    {
        let failure = mount_frame_headers(session, frame, layer_range.start, &raw_bytes, &mut tree);
        error_message = error_message.or(failure);
    }

    Ok(InspectView::new(
        session,
        target,
        label,
        backing,
        raw_bytes,
        tree,
        error_message,
    ))
}
/// Only the sequence active at the selected unit can establish its
/// conditional header fields. A later sequence must not change this view.
fn mount_frame_headers(
    session: &AnalysisSession,
    frame: &crate::MediaFrame,
    base: usize,
    raw: &Bytes,
    tree: &mut SyntaxTree,
) -> Option<String> {
    let payloads: std::collections::HashMap<_, _> = tree
        .nodes
        .iter()
        .filter(|n| n.name() == "payload")
        .map(|n| (n.span.byte_range(), n.id))
        .collect();
    let mut error = None;
    for &id in &frame.sub_units {
        let Some(unit) = session.sub_unit(id) else {
            continue;
        };
        if !matches!(
            unit.kind,
            crate::SubUnitKind::Tagged {
                schema: crate::units::AV1_OBU,
                code: 3 | 6
            }
        ) || unit.byte_range.start < base
            || unit.byte_range.end - base > raw.len()
        {
            continue;
        }
        let Some(seq) = session
            .presentation()
            .action_for_unit(id)
            .and_then(|a| a.configuration)
            .and_then(|c| crate::ingest::av1::sequence(session, c))
        else {
            continue;
        };
        let end = unit.byte_range.end - base;
        let Ok(obu) = Av1Obu::decode_exact(raw.slice(unit.byte_range.start - base..end)) else {
            // The outer OBU inspector owns a framing failure.
            continue;
        };
        if !matches!(
            obu.header.obu_type,
            Av1ObuType::Frame | Av1ObuType::FrameHeader
        ) {
            continue;
        }
        let start = end - obu.payload.len();
        let Some(&parent) = payloads.get(&(start..end)) else {
            continue;
        };
        let (report, _) = Av1FrameHeaderPrefix::inspect_prefix_with(
            obu.payload,
            Av1FrameContext {
                sequence: seq,
                obu_type: obu.header.obu_type,
                extension: obu.header.extension,
            },
        );
        if let Err(e) = report.parsed {
            error.get_or_insert_with(|| e.to_string());
        }
        // Keep the same field paths before and after the full contextual
        // read. The standalone prefix root is outside the OBU grammar.
        let roots: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(wire_codec::NodeId(0)))
            .map(|n| n.id)
            .collect();
        if let Err(e) = tree.try_graft(
            parent,
            wire_codec::Graft::Selected {
                tree: &report.tree,
                roots: &roots,
                byte_shift: start as u32,
            },
        ) {
            error.get_or_insert_with(|| e.to_string());
        }
    }
    error
}

fn inspect_rtp_packet(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = RtpTrivialPacket::inspect_bytes(slice.clone());
    let Ok(packet) = &report.parsed else {
        return from_report(slice, report);
    };
    if packet.header.payload_type() != MPA_AUDIO {
        return from_report(slice, report);
    }

    // This is only the physical MPA payload. The complete access unit can
    // have multiple packet origins and has its own codec inspection layer.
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
    let (child, error) = trace(MpaPayload::inspect_bytes(packet.payload.clone()));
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
    let Some((child, err)) = inspect_flv_payload(tag.body_with_filter.body, config, parameters)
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
        let (mut child, error) = (syntax.trace)(body.slice(pos..pos + n));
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

/// Length prefixes, in-band parameter changes and codec syntax belong to
/// the video sample regardless of the enclosing container.
fn inspect_video_sample(
    codec: CodecKind,
    body: Bytes,
    width: u8,
    parameters: &VideoParameters,
) -> Option<(SyntaxTree, Option<String>)> {
    Some(match codec {
        crate::codecs::AVC => trace(AvccNaluStream::inspect_bytes_with(
            body,
            (width, parameters.avc()),
        )),
        crate::codecs::HEVC => trace(HvccNaluStream::inspect_bytes_with(
            body,
            (width, parameters.hevc()),
        )),
        crate::codecs::AV1 => trace(Av1ObuStream::inspect_bytes(body)),
        crate::codecs::VP8 => trace(Vp8Frame::inspect_bytes(body)),
        crate::codecs::VP9 => trace(Vp9Superframe::inspect_sample(body)),
        _ => return None,
    })
}

fn vp_codec(codec: &CodecKind) -> Option<VpCodec> {
    match codec.id() {
        Some(crate::codecs::VP8_ID) => Some(VpCodec::Vp8),
        Some(crate::codecs::VP9_ID) => Some(VpCodec::Vp9),
        _ => None,
    }
}

fn inspect_flv_payload(
    body: FLVTagBody,
    config: FlvConfig,
    parameters: &VideoParameters,
) -> Option<(SyntaxTree, Option<String>)> {
    Some(match body {
        FLVTagBody::Video { header, body } => {
            let (codec, kind, _, sequence, _) = classify_video_header(&header);
            if kind == FrameKind::Signaling || (!sequence && body.is_empty()) {
                return None;
            }
            if !sequence {
                let width = config.nalu_length_size(&codec).unwrap_or(0);
                return inspect_video_sample(codec, body, width, parameters);
            }
            match codec {
                crate::codecs::AVC => trace(AvcDecoderConfigurationRecord::inspect_bytes(body)),
                crate::codecs::HEVC => trace(HevcDecoderConfigurationRecord::inspect_bytes(body)),
                crate::codecs::AV1 => trace(Av1CodecConfigurationRecord::inspect_checked(body)),
                crate::codecs::VP8 | crate::codecs::VP9 => trace(
                    VpCodecConfigurationRecord::inspect_vpcc_flexible(body, vp_codec(&codec)?),
                ),
                _ => return None,
            }
        }
        FLVTagBody::Audio { header, body } => {
            let audio = classify_audio_header(&header);
            let binding = crate::audio::binding(&audio.codec)?;
            let syntax = binding.flv_syntax(audio.kind, config.audio_mapping)?;
            (syntax.trace)(body)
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
#[wire(name = "redacted_transcript")]
#[wire_transient(start_line)]
#[wire_transient(field)]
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
}

#[cfg(test)]
mod http_tests;
