use std::fmt::Write;

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::{obu::Av1Obu, seq::Av1SequenceHeader};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{hvcc::HevcDecoderConfigurationRecord, nalu::HevcNalUnit};
use codec_vp8::frame::Vp8Frame;
use codec_vp9::header::Vp9FrameHeader;
use flv_formats::{header::FLVHeader, tag::FLVTag};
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
        InspectTarget::FlvTag => from_report(&slice, FLVTag::inspect_bytes(slice.clone())),
        InspectTarget::H264Nalu => from_report(&slice, NalUnit::inspect_bytes(slice.clone())),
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
        InspectTarget::H264AvccConfig => from_report(
            &slice,
            AvcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::HevcNalu => from_report(&slice, HevcNalUnit::inspect_bytes(slice.clone())),
        InspectTarget::HevcHvccConfig => from_report(
            &slice,
            HevcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::Av1Obu => from_report(&slice, Av1Obu::inspect_bytes(slice.clone())),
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

    Ok(InspectView {
        target,
        label: label.to_owned(),
        backing,
        payload_kind: PayloadKind::for_target(target),
        raw_bytes,
        tree,
        error_message,
    })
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
    for node in &tree.nodes {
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
