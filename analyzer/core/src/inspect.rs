mod framing;
mod http;
mod mp4;

pub use mp4::Mp4ExpandError;

use std::fmt::Write;

use codec_aac::adts::AdtsFrame;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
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
use codec_opus::{head::OpusHead, packet::OpusPacket};
use codec_vp8::{
    frame::Vp8Frame,
    vpcc::{VpCodec, VpCodecConfigurationRecord},
};
use codec_vp9::superframe::{Vp9Superframe, Vp9SuperframeIndex};
use dash_formats::mpd::Mpd;
use flv_formats::tag::{FLVTag, flv_tag_body::FLVTagBody};
use hls_formats::playlist::HlsPlaylist;
use rtp_formats::{
    codec::h264::packet::RtpH264Packet,
    packet::RtpTrivialPacket,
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
    Coverage, InspectReport, InspectTextReader, SyntaxTree, TextCursor, TextInspect, WireDecode,
    WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    CodecKind, FrameKind,
    errors::AnalyzerResult,
    index::parameters::VideoParameters,
    ingest::flv::{FlvConfig, classify_audio_header, classify_video_header},
    lineage::{ByteBacking, LineageNode, PayloadKind},
    model::{AnalysisSession, InspectTarget},
};

/// Result of running on-demand [`WireInspect`] / [`TextInspect`] on a single [`LineageNode`].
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
    source: crate::SourceId,
    transport: Option<http::Payload>,
    // Grafts only append. A rejected page cannot fit later in this view.
    blocked_mp4_ranges: std::collections::HashSet<wire_codec::NodeId>,
}

/// Inspect a specific [`LineageNode`] from a [`crate::lineage::LineageStack`], preserving outer
/// enclosing boundaries so continuous Hex viewers can render nested ranges simultaneously.
pub fn inspect_lineage_node(
    session: &AnalysisSession,
    node: &LineageNode,
) -> AnalyzerResult<InspectView> {
    inspect_target_bytes(
        session,
        node.target,
        &node.label,
        node.backing.clone(),
        node.frame_id,
    )
}

fn inspect_target_bytes(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    mut backing: ByteBacking,
    frame: Option<crate::FrameId>,
) -> AnalyzerResult<InspectView> {
    let slice = match &backing {
        ByteBacking::StreamSlice { layer_range, .. } => {
            session.source.slice_bytes(layer_range.clone())?
        }
        ByteBacking::Reassembled { bytes, .. }
        | ByteBacking::Redacted { bytes }
        | ByteBacking::Http { bytes, .. } => bytes.clone(),
    };
    let parameters = match (&backing, target) {
        (
            ByteBacking::StreamSlice { layer_range, .. },
            InspectTarget::FlvTag
            | InspectTarget::Mp4Sample
            | InspectTarget::AnnexB
            | InspectTarget::H264Nalu
            | InspectTarget::H264Pps
            | InspectTarget::HevcNalu,
        ) => session.video_parameters(frame, layer_range.start),
        _ => &VideoParameters::Missing,
    };
    let (raw_bytes, mut tree, mut error_message) = match target {
        InspectTarget::FlvHeader => {
            from_report(&slice, framing::FileHeader::inspect_bytes(slice.clone()))
        }
        InspectTarget::FlvPreviousTagSize => framing::previous_size(session, &backing, &slice),
        InspectTarget::FlvTag => {
            let context = match &backing {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.flv_config_at(layer_range.start)
                }
                _ => FlvConfig::default(),
            };
            inspect_flv_tag_tree(&slice, context, parameters)
        }
        InspectTarget::AnnexB | InspectTarget::IvfHeader | InspectTarget::IvfFrame => {
            framing::inspect(session, target, &slice, frame, parameters)
        }
        InspectTarget::AacAdtsFrame => from_report(&slice, AdtsFrame::inspect_bytes(slice.clone())),
        InspectTarget::OpusSpecificBox => from_report(
            &slice,
            codec_opus::dops::OpusSpecificBox::inspect_bytes(slice.clone()),
        ),
        InspectTarget::VpCodecConfig
            if let Some(codec) = frame
                .and_then(|id| session.frame(id))
                .and_then(|f| vp_codec(&f.codec)) =>
        {
            from_report(
                &slice,
                VpCodecConfigurationRecord::inspect_vpcc_flexible(slice.clone(), codec),
            )
        }
        InspectTarget::VpCodecConfig if slice.len() == 8 => from_report(
            &slice,
            codec_vp8::vpcc::VpCodecConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::VpCodecConfig => from_report(
            &slice,
            codec_vp8::vpcc::VpcCFullBox::inspect_bytes(slice.clone()),
        ),
        InspectTarget::OpusHead => from_report(&slice, OpusHead::inspect_bytes(slice.clone())),
        InspectTarget::OpusPacket => from_report(&slice, OpusPacket::inspect_bytes(slice.clone())),
        InspectTarget::H264Nalu => from_report(
            &slice,
            NalUnit::inspect_bytes_with(slice.clone(), parameters.avc()),
        ),
        InspectTarget::H264Sps | InspectTarget::H264Pps => {
            // Standalone parameter-set views use body-relative coordinates.
            let skip = NalUnit::HEADER_LEN.min(slice.len());
            if let ByteBacking::StreamSlice { layer_range, .. } = &mut backing {
                layer_range.start += skip;
            }
            let body = slice.slice(skip..);
            if target == InspectTarget::H264Sps {
                from_report(&body, Sps::inspect_bytes(body.clone()))
            } else {
                from_report(&body, parameters.avc().inspect_pps(body.clone()))
            }
        }
        InspectTarget::H264AvccConfig => from_report(
            &slice,
            AvcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::HevcNalu => from_report(
            &slice,
            HevcNalUnit::inspect_bytes_with(slice.clone(), parameters.hevc()),
        ),
        InspectTarget::HevcHvccConfig => from_report(
            &slice,
            HevcDecoderConfigurationRecord::inspect_bytes(slice.clone()),
        ),
        InspectTarget::Av1Config => from_report(
            &slice,
            Av1CodecConfigurationRecord::inspect_checked(slice.clone()),
        ),
        InspectTarget::Av1Obu => from_report(&slice, Av1Obu::inspect_bytes(slice.clone())),
        InspectTarget::Av1SequenceHeader => {
            from_report(&slice, Av1SequenceHeader::inspect_bytes(slice.clone()))
        }
        InspectTarget::Vp8Frame => from_report(&slice, Vp8Frame::inspect_bytes(slice.clone())),
        InspectTarget::Vp9SuperframeIndex => {
            from_report(&slice, Vp9SuperframeIndex::inspect_bytes(slice.clone()))
        }
        InspectTarget::Vp9FrameHeader => {
            from_report(&slice, Vp9Superframe::inspect_sample(slice.clone()))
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
        InspectTarget::RtcpCompound => from_report(
            &slice,
            RtcpCompoundPacket::inspect_bytes_with(slice.clone(), RtcpValidationMode::ReducedSize),
        ),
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
        InspectTarget::IsobmffBox => mp4::inspect_box(session, &backing, &slice),
        InspectTarget::Mp4Sample => mp4::inspect_sample(session, frame, &slice, parameters),
        InspectTarget::HlsPlaylist => inspect_text_bytes::<HlsPlaylist>(&slice),
        InspectTarget::DashMpd => inspect_text_bytes::<Mpd>(&slice),
        InspectTarget::Http(kind) => http::inspect(kind, &slice),
        InspectTarget::RawBytes => match &backing {
            ByteBacking::Redacted { .. } => {
                let tree = transcript_tree(&slice);
                (slice, tree, None)
            }
            _ => from_report(&slice, framing::Raw::inspect_bytes(slice.clone())),
        },
    };

    if matches!(
        target,
        InspectTarget::Mp4Sample
            | InspectTarget::IvfFrame
            | InspectTarget::FlvTag
            | InspectTarget::Av1Obu
    ) && let Some(frame) = frame
        .and_then(|id| session.frame(id))
        .filter(|f| f.codec == CodecKind::Av1)
        && let ByteBacking::StreamSlice { layer_range, .. } = &backing
    {
        let failure = mount_frame_headers(session, frame, layer_range.start, &raw_bytes, &mut tree);
        error_message = error_message.or(failure);
    }
    let mut payload_kind = PayloadKind::for_target(target);
    if let InspectTarget::Http(kind) = target {
        payload_kind = kind.payload_kind(&raw_bytes);
    } else if matches!(backing, ByteBacking::Redacted { .. }) {
        payload_kind = PayloadKind::TextUtf8;
    } else if payload_kind == PayloadKind::Binary && !tree.ebsp_escapes.is_empty() {
        payload_kind = PayloadKind::EbspNal;
    }

    let mut view = InspectView {
        source: session.source_id,
        transport: http::Payload::new(target, &tree),
        blocked_mp4_ranges: Default::default(),
        target,
        label: label.to_owned(),
        backing,
        payload_kind,
        raw_bytes,
        tree,
        error_message,
    };
    view.append_transport_packets(session, 0);
    Ok(view)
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
        if !matches!(unit.kind, crate::SubUnitKind::Av1Obu { obu_type: 3 | 6 })
            || unit.byte_range.start < base
            || unit.byte_range.end - base > raw.len()
        {
            continue;
        }
        let Some(seq) = session
            .presentation()
            .action_for_unit(id)
            .and_then(|a| a.configuration)
            .and_then(|c| session.index.producers.sequence(c))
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
        tree.mount_subtree(parent, start as u32, report.tree);
    }
    error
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
    let Some((child, err)) = inspect_flv_payload(tag.body_with_filter.body, config, parameters)
    else {
        return (slice.clone(), tree, None);
    };
    tree.mount_subtree(node.id, range.start as u32, child);
    (slice.clone(), tree, err)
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
        CodecKind::H264 => trace(AvccNaluStream::inspect_bytes_with(
            body,
            (width, parameters.avc()),
        )),
        CodecKind::Hevc => trace(HvccNaluStream::inspect_bytes_with(
            body,
            (width, parameters.hevc()),
        )),
        CodecKind::Av1 => trace(Av1ObuStream::inspect_bytes(body)),
        CodecKind::Vp8 => trace(Vp8Frame::inspect_bytes(body)),
        CodecKind::Vp9 => trace(Vp9Superframe::inspect_sample(body)),
        _ => return None,
    })
}

fn vp_codec(codec: &CodecKind) -> Option<VpCodec> {
    match codec {
        CodecKind::Vp8 => Some(VpCodec::Vp8),
        CodecKind::Vp9 => Some(VpCodec::Vp9),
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
                CodecKind::H264 => trace(AvcDecoderConfigurationRecord::inspect_bytes(body)),
                CodecKind::Hevc => trace(HevcDecoderConfigurationRecord::inspect_bytes(body)),
                CodecKind::Av1 => trace(Av1CodecConfigurationRecord::inspect_checked(body)),
                CodecKind::Vp8 | CodecKind::Vp9 => trace(
                    VpCodecConfigurationRecord::inspect_vpcc_flexible(body, vp_codec(&codec)?),
                ),
                _ => return None,
            }
        }
        FLVTagBody::Audio { header, body } => {
            let audio = classify_audio_header(&header);
            match (audio.codec, audio.kind) {
                (CodecKind::Aac, FrameKind::Config) => {
                    trace(AudioSpecificConfig::inspect_bytes(body))
                }
                (CodecKind::Opus, FrameKind::Config) => trace(OpusHead::inspect_bytes(body)),
                (CodecKind::Opus, FrameKind::Audio) if !config.opus_multistream => {
                    trace(OpusPacket::inspect_bytes(body))
                }
                _ => return None,
            }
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

/// Whether the inspected record decoded without error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeState {
    Ok,
    Failed,
}

/// The one summary every view renders partial coverage from.
///
/// Wording that claims validation or rules out media corruption is only allowed when
/// [`DecodeState::Ok`]; omitted ranges in a failed record only cover the prefix before the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageSummary {
    pub coverage: Coverage,
    pub decode: DecodeState,
}

impl CoverageSummary {
    /// Summarize `tree`, treating any root failure or reported `error` as a failed decode.
    /// Returns `None` when the tree shows everything it decoded.
    pub fn new(tree: &SyntaxTree, error: Option<&str>) -> Option<Self> {
        let coverage = tree.coverage();
        coverage.is_partial().then_some(Self {
            coverage,
            decode: if coverage.root_ok && error.is_none() {
                DecodeState::Ok
            } else {
                DecodeState::Failed
            },
        })
    }

    /// Single-line plain text used by the CLI and text reports.
    pub fn line(&self) -> String {
        let Coverage {
            omitted_entries,
            omitted_ranges,
            budget_exhausted,
            ..
        } = self.coverage;
        let omitted = (omitted_ranges > 0).then(|| {
            format!("{omitted_entries} table entries omitted across {omitted_ranges} range(s)")
        });
        let budget = budget_exhausted.then_some("inspection output budget exhausted");
        let facts = [omitted.as_deref(), budget]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
        let verdict = match (self.decode, budget_exhausted) {
            (DecodeState::Ok, false) => "all entries decoded and validated; expand on demand",
            (DecodeState::Ok, true) => "decode succeeded, not media corruption",
            (DecodeState::Failed, _) if omitted_ranges > 0 => {
                "omitted entries precede the parse error and were validated; see the parse error"
            }
            (DecodeState::Failed, _) => {
                "trailing syntax nodes omitted; the record failed to parse, see the diagnostics"
            }
        };
        format!("Coverage: partial ({facts}; {verdict})")
    }
}

impl InspectView {
    /// Coverage summary that accounts for both the tree and the reported parse error.
    pub fn coverage_summary(&self) -> Option<CoverageSummary> {
        CoverageSummary::new(&self.tree, self.error_message.as_deref())
    }
}

/// Format a [`SyntaxTree`] into indented human-readable lines with byte/bit coordinates.
pub fn format_syntax_tree_text(tree: &SyntaxTree) -> String {
    format_tree_text(tree, CoverageSummary::new(tree, None))
}

/// Format an [`InspectView`], including the coverage summary derived from its parse result.
pub fn format_view_text(view: &InspectView) -> String {
    format_tree_text(&view.tree, view.coverage_summary())
}

fn format_tree_text(tree: &SyntaxTree, coverage: Option<CoverageSummary>) -> String {
    let mut out = String::new();
    let mut has_child = vec![false; tree.nodes.len()];
    for node in &tree.nodes {
        if let Some(pid) = node.parent
            && let Some(slot) = has_child.get_mut(pid.index())
        {
            *slot = true;
        }
    }
    for nid in tree.preorder_ids() {
        let Some(node) = tree.get(nid) else {
            continue;
        };
        let indent = "  ".repeat(node.depth as usize);
        let span = node.span;
        // Validation is stated once in the coverage line, never per omitted row.
        let meaning = if matches!(node.value, wire_codec::SyntaxValue::OmittedRange { .. }) {
            if has_child[nid.index()] {
                " (expanded)".to_owned()
            } else {
                " (omitted; expand to inspect)".to_owned()
            }
        } else {
            node.meaning
                .as_ref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default()
        };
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
    for diag in &tree.diagnostics {
        let _ = writeln!(
            out,
            "Diagnostic [@{}:{}]: {}",
            diag.span.start.byte, diag.span.start.bit, diag.message
        );
    }
    if let Some(summary) = coverage {
        let _ = writeln!(out, "{}", summary.line());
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

    #[test]
    fn coverage_line_never_claims_validation_for_failed_records() {
        let partial = |omitted_ranges, budget_exhausted| Coverage {
            omitted_entries: if omitted_ranges > 0 { 100 } else { 0 },
            omitted_ranges,
            budget_exhausted,
            root_ok: true,
        };
        for (ranges, budget) in [(1, false), (0, true), (2, true)] {
            let failed = CoverageSummary {
                coverage: partial(ranges, budget),
                decode: DecodeState::Failed,
            }
            .line();
            assert!(!failed.contains("not media corruption"), "{failed}");
            assert!(!failed.contains("decode succeeded"), "{failed}");
            assert!(!failed.contains("all entries decoded"), "{failed}");
            let ok = CoverageSummary {
                coverage: partial(ranges, budget),
                decode: DecodeState::Ok,
            }
            .line();
            assert!(ok.starts_with("Coverage: partial ("), "{ok}");
        }

        // A root failure or a reported error both count as a failed decode.
        let tree = SyntaxTree {
            output_budget_exhausted: true,
            ..Default::default()
        };
        assert_eq!(
            CoverageSummary::new(&tree, Some("boom")).map(|s| s.decode),
            Some(DecodeState::Failed)
        );
    }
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

        let session = AnalysisSession::from_assembled(
            crate::ByteSource::from_bytes("inspect_test.bin", Bytes::from(combined)),
            crate::InputFormat::Unknown,
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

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
        let bmff_view = inspect(InspectTarget::IsobmffBox, "ftyp", ftyp_range);
        assert_eq!(bmff_view.error_message, None);
        assert_eq!(bmff_view.payload_kind, PayloadKind::Binary);
        assert!(bmff_view.tree.nodes.len() > 3);
        assert!(bmff_view.tree.find_by_path("major_brand").is_some());

        let hls_view = inspect(InspectTarget::HlsPlaylist, "index.m3u8", hls_range);
        assert_eq!(hls_view.error_message, None);
        assert_eq!(hls_view.payload_kind, PayloadKind::TextUtf8);
        assert!(hls_view.tree.nodes.len() > 3);

        let mpd_view = inspect(InspectTarget::DashMpd, "manifest.mpd", mpd_range);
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
            let session = AnalysisSession::from_assembled(
                crate::ByteSource::from_bytes("rtcp_test.bin", bytes),
                crate::InputFormat::Unknown,
                None,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            );
            let view = inspect_target_bytes(
                &session,
                InspectTarget::RtcpCompound,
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
