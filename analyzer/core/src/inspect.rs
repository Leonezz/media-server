use std::fmt::Write;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::{
    obu::{Av1Obu, Av1ObuType},
    seq::Av1SequenceHeader,
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{hvcc::HevcDecoderConfigurationRecord, nalu::HevcNalUnit};
use codec_vp8::frame::Vp8Frame;
use codec_vp9::header::Vp9FrameHeader;
use flv_formats::{
    header::FLVHeader,
    tag::{
        FLVTag, audio_tag_header::AudioTagHeader, flv_tag_body::FLVTagBody,
        video_tag_header::CodecID, video_tag_header::VideoTagHeader,
    },
};
use rtp_formats::{
    codec::h264::packet::RtpH264Packet, packet::RtpTrivialPacket,
    rtcp::compound_packet::RtcpCompoundPacket,
};
use rtsp_formats::{
    interleaved::RtspInterleavedPacket, request::RtspRequest, response::RtspResponse,
};
use sdp_formats::session::Sdp;
use stun_formats::message::Message as StunMessage;
use tokio_util::bytes::Bytes;
use turn_formats::channel_data::ChannelData as TurnChannelData;
use wire_codec::{InspectReport, SyntaxTree, TextInspect, WireInspect, WireInspectWith};

use crate::{
    errors::AnalyzerResult,
    model::{AnalysisSession, InspectTarget, LineageLayer},
    projection::{ByteBacking, LineageNode, PayloadKind},
};

/// Result of running on-demand [`WireInspect`] / [`TextInspect`] on a single [`LineageLayer`].
#[derive(Debug, Clone)]
pub struct InspectView {
    pub target: InspectTarget,
    pub label: String,
    pub backing: ByteBacking,
    pub payload_kind: PayloadKind,
    /// Exact byte buffer matching `tree`'s [`wire_codec::BitSpan`] coordinates 1:1.
    pub raw_bytes: Bytes,
    pub tree: SyntaxTree,
    pub error_message: Option<String>,
}

/// Inspect a specific [`LineageNode`] from a [`crate::projection::LineageStack`], preserving outer
/// enclosing boundaries so continuous Hex viewers can render nested ranges simultaneously.
pub fn inspect_lineage_node(
    session: &AnalysisSession,
    node: &LineageNode,
) -> AnalyzerResult<InspectView> {
    inspect_target_bytes(
        session,
        node.target,
        &node.label,
        node.byte_range.clone(),
        node.backing.clone(),
    )
}

/// Inspect a specific [`LineageLayer`] on demand, returning the exact byte slice, populated
/// [`SyntaxTree`], EBSP `0x03` escape offsets, and any partial parse diagnostic.
pub fn inspect_layer(
    session: &AnalysisSession,
    layer: &LineageLayer,
) -> AnalyzerResult<InspectView> {
    let backing = ByteBacking::StreamSlice {
        outer_range: layer.byte_range.clone(),
        layer_range: layer.byte_range.clone(),
    };
    inspect_target_bytes(
        session,
        layer.target,
        &layer.label,
        layer.byte_range.clone(),
        backing,
    )
}

fn inspect_target_bytes(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    range: std::ops::Range<usize>,
    mut backing: ByteBacking,
) -> AnalyzerResult<InspectView> {
    let slice = session.source.slice_bytes(range)?;
    let (raw_bytes, tree, error_message) = match target {
        InspectTarget::FlvHeader => from_report(&slice, FLVHeader::inspect_bytes(slice.clone())),
        InspectTarget::FlvTag => inspect_flv_tag_tree(&slice),
        InspectTarget::H264Nalu => inspect_h264_nalu_tree(&slice),
        InspectTarget::H264Sps => {
            let body = if slice.len() > 1 {
                if let ByteBacking::StreamSlice { layer_range, .. } = &mut backing {
                    layer_range.start = (layer_range.start + 1).min(layer_range.end);
                }
                slice.slice(1..)
            } else {
                slice.clone()
            };
            from_report(&body, Sps::inspect_bytes(body.clone()))
        }
        InspectTarget::H264Pps => {
            let body = if slice.len() > 1 {
                if let ByteBacking::StreamSlice { layer_range, .. } = &mut backing {
                    layer_range.start = (layer_range.start + 1).min(layer_range.end);
                }
                slice.slice(1..)
            } else {
                slice.clone()
            };
            from_report(
                &body,
                Pps::inspect_bytes_with(body.clone(), ChromaFormatIdc::Chroma420),
            )
        }
        InspectTarget::H264AvccConfig => inspect_h264_avcc_tree(&slice),
        InspectTarget::HevcNalu => from_report(&slice, HevcNalUnit::inspect_bytes(slice.clone())),
        InspectTarget::HevcHvccConfig => from_report(
            &slice,
            HevcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::Av1Obu => inspect_av1_obu_tree(&slice),
        InspectTarget::Av1SequenceHeader => {
            from_report(&slice, Av1SequenceHeader::inspect_bytes(slice.clone()))
        }
        InspectTarget::Vp8Frame => from_report(&slice, Vp8Frame::inspect_bytes(slice.clone())),
        InspectTarget::Vp9FrameHeader => {
            from_report(&slice, Vp9FrameHeader::inspect_bytes(slice.clone()))
        }
        InspectTarget::AacAudioSpecificConfig => {
            from_report(&slice, AudioSpecificConfig::inspect_bytes(slice.clone()))
        }
        InspectTarget::RtpPacket => {
            from_report(&slice, RtpTrivialPacket::inspect_bytes(slice.clone()))
        }
        InspectTarget::RtpH264Packet => {
            from_report(&slice, RtpH264Packet::inspect_bytes(slice.clone()))
        }
        InspectTarget::RtcpCompound => {
            from_report(&slice, RtcpCompoundPacket::inspect_bytes(slice.clone()))
        }
        InspectTarget::StunMessage => {
            from_report(&slice, StunMessage::inspect_bytes(slice.clone()))
        }
        InspectTarget::TurnChannelData => {
            from_report(&slice, TurnChannelData::inspect_bytes(slice.clone()))
        }
        InspectTarget::RtspInterleaved => {
            from_report(&slice, RtspInterleavedPacket::inspect_bytes(slice.clone()))
        }
        InspectTarget::RtspRequest => inspect_text_bytes::<RtspRequest>(&slice),
        InspectTarget::RtspResponse => inspect_text_bytes::<RtspResponse>(&slice),
        InspectTarget::SdpSession => inspect_text_bytes::<Sdp>(&slice),
        InspectTarget::RawBytes => (slice, SyntaxTree::default(), None),
    };

    let mut payload_kind = PayloadKind::for_target(target);
    if payload_kind == PayloadKind::Binary && !tree.ebsp_escapes.is_empty() {
        payload_kind = PayloadKind::EbspNal;
    }

    Ok(InspectView {
        target,
        label: label.to_owned(),
        backing,
        payload_kind,
        raw_bytes,
        tree,
        error_message,
    })
}

fn find_child_span_by_name(
    tree: &SyntaxTree,
    name: &str,
    max_len: usize,
) -> Option<(wire_codec::NodeId, usize)> {
    tree.nodes.iter().find_map(|n| {
        if n.name() == name {
            let r = n.span.byte_range();
            if r.start <= max_len && r.end <= max_len {
                return Some((n.id, r.start));
            }
        }
        None
    })
}

fn inspect_h264_nalu_tree(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = NalUnit::inspect_bytes(slice.clone());
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    let mut tree = report.tree;

    if let Ok(ref nalu) = report.parsed
        && !nalu.body.is_empty()
    {
        let (body_id, body_start) = find_child_span_by_name(&tree, "body", slice.len())
            .or_else(|| tree.root().map(|r| (r.id, 1usize.min(slice.len()))))
            .unwrap_or((wire_codec::NodeId(0), 0));
        match nalu.header.nal_unit_type {
            NALUType::SPS => {
                let sps_rep = Sps::inspect_bytes(nalu.body.clone());
                tree.mount_subtree(body_id, body_start as u32, sps_rep.tree);
            }
            NALUType::PPS => {
                let pps_rep =
                    Pps::inspect_bytes_with(nalu.body.clone(), ChromaFormatIdc::Chroma420);
                tree.mount_subtree(body_id, body_start as u32, pps_rep.tree);
            }
            _ => {}
        }
    }

    (slice.clone(), tree, err)
}

fn inspect_h264_avcc_tree(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = AvcDecoderConfigurationRecord::inspect_bytes(slice.clone());
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    let mut tree = report.tree;

    let slots: Vec<(wire_codec::NodeId, std::ops::Range<usize>)> = tree
        .nodes
        .iter()
        .filter_map(|n| {
            if n.name() == "nalu_bytes" {
                let r = n.span.byte_range();
                if !r.is_empty() && r.end <= slice.len() {
                    return Some((n.id, r));
                }
            }
            None
        })
        .collect();

    for (node_id, range) in slots {
        let sub = slice.slice(range.clone());
        let (_, nalu_tree, _) = inspect_h264_nalu_tree(&sub);
        tree.mount_subtree(node_id, range.start as u32, nalu_tree);
    }

    (slice.clone(), tree, err)
}

fn inspect_flv_tag_tree(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = FLVTag::inspect_bytes(slice.clone());
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    let mut tree = report.tree;

    let Some((payload_id, p_start)) = find_child_span_by_name(&tree, "payload", slice.len()) else {
        return (slice.clone(), tree, err);
    };

    if let Ok(ref tag) = report.parsed {
        match &tag.body_with_filter.body {
            FLVTagBody::Video {
                header: VideoTagHeader::Legacy(vh),
                body,
            } if vh.get_codec_id() == CodecID::AVC && !body.is_empty() => {
                if vh.is_sequence_header() {
                    let (_, avcc_tree, _) = inspect_h264_avcc_tree(body);
                    tree.mount_subtree(payload_id, p_start as u32, avcc_tree);
                } else if vh.is_avc_nalu() {
                    // Mount 4-byte length-prefixed AVCC NALUs (fallback for standard FLV AVC payload).
                    let mut off = 0usize;
                    while off + 4 <= body.len() {
                        let len = u32::from_be_bytes([
                            body[off],
                            body[off + 1],
                            body[off + 2],
                            body[off + 3],
                        ]) as usize;
                        if len == 0 || off + 4 + len > body.len() {
                            break;
                        }
                        let nalu_slice = body.slice(off + 4..off + 4 + len);
                        let (_, nalu_tree, _) = inspect_h264_nalu_tree(&nalu_slice);
                        tree.mount_subtree(payload_id, (p_start + off + 4) as u32, nalu_tree);
                        off += 4 + len;
                    }
                }
            }
            FLVTagBody::Audio {
                header: AudioTagHeader::Legacy(ah),
                body,
            } if ah.is_aac() && ah.is_aac_sequence_header() && !body.is_empty() => {
                let asc_rep = AudioSpecificConfig::inspect_bytes(body.clone());
                tree.mount_subtree(payload_id, p_start as u32, asc_rep.tree);
            }
            _ => {}
        }
    }

    (slice.clone(), tree, err)
}

fn inspect_av1_obu_tree(slice: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    let report = Av1Obu::inspect_bytes(slice.clone());
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    let mut tree = report.tree;

    if let Ok(ref obu) = report.parsed
        && obu.header.obu_type == Av1ObuType::SequenceHeader
        && !obu.payload.is_empty()
        && let Some((payload_id, p_start)) = find_child_span_by_name(&tree, "payload", slice.len())
    {
        let seq_rep = Av1SequenceHeader::inspect_bytes(obu.payload.clone());
        tree.mount_subtree(payload_id, p_start as u32, seq_rep.tree);
    }

    (slice.clone(), tree, err)
}

fn from_report<T, E: std::fmt::Display>(
    buf: &Bytes,
    report: InspectReport<T, E>,
) -> (Bytes, SyntaxTree, Option<String>) {
    let err = report.parsed.err().map(|e| e.to_string());
    (buf.clone(), report.tree, err)
}

fn inspect_text_bytes<T: TextInspect>(buf: &Bytes) -> (Bytes, SyntaxTree, Option<String>) {
    match std::str::from_utf8(buf) {
        Ok(text) => from_report(buf, T::inspect_text(text)),
        Err(err) => (buf.clone(), SyntaxTree::default(), Some(err.to_string())),
    }
}

/// Format a [`SyntaxTree`] into indented human-readable lines with byte/bit coordinates.
pub fn format_syntax_tree_text(tree: &SyntaxTree) -> String {
    let mut out = String::new();
    for nid in tree.preorder_ids() {
        let Some(node) = tree.get(nid) else {
            continue;
        };
        let indent = "  ".repeat(node.depth as usize);
        let span = node.span;
        let meaning = node
            .meaning
            .as_ref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let unit = node.unit().map(|u| format!(" {u}")).unwrap_or_default();
        let _ = writeln!(
            out,
            "{indent}{name}: {val}{unit}{meaning}  [@{b}:{bit}, {eb}b/{pb}b]",
            name = node.display_name(),
            val = node.formatted_value(),
            b = span.start.byte,
            bit = span.start.bit,
            eb = span.effective_bits,
            pb = span.wire_bits(),
        );
    }
    if !tree.ebsp_escapes.is_empty() {
        let _ = writeln!(out, "EBSP 0x03 escapes at bytes: {:?}", tree.ebsp_escapes);
    }
    if !tree.diagnostics.is_empty() {
        for diag in &tree.diagnostics {
            let _ = writeln!(
                out,
                "Diagnostic [@{}:{}]: {}",
                diag.span.start.byte, diag.span.start.bit, diag.message
            );
        }
    }
    for att in &tree.attachments {
        let _ = writeln!(
            out,
            "--- Attachment: {} ({}B) ---",
            att.label,
            att.bytes.len()
        );
        out.push_str(&format_syntax_tree_text(&att.tree));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisSession, EntityAnchor, demo};

    #[test]
    fn unified_flv_tag_inspect_mounts_avcc_nalu_and_sps() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let cfg_frame = session
            .frames
            .iter()
            .find(|f| f.kind == crate::FrameKind::Config && f.codec == crate::CodecKind::H264)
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
        assert!(names.contains(&"h264_nal_unit"));
        assert!(names.contains(&"h264_sps"));
        assert!(names.contains(&"profile_idc"));
    }
}
