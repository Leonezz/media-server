mod framing;
mod http;

use std::fmt::Write;

use codec_aac::adts::AdtsFrame;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::{av1c::Av1CodecConfigurationRecord, obu::Av1Obu, seq::Av1SequenceHeader};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    avcc::AvccNaluStream,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::{HevcDecoderConfigurationRecord, HvccNaluStream},
    nalu::HevcNalUnit,
};
use codec_opus::{head::OpusHead, packet::OpusPacket};
use codec_vp8::frame::Vp8Frame;
use dash_formats::mpd::Mpd;
use flv_formats::{
    header::FLVHeader,
    tag::{
        FLVTag,
        audio_tag_header::AudioTagHeader,
        enhanced::ex_audio::ex_audio_header::{AudioFourCC, AudioPacketType},
        flv_tag_body::FLVTagBody,
    },
};
use hls_formats::playlist::HlsPlaylist;
use mp4_formats::mp4_box::Mp4Box;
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
use wire_codec::{
    InspectReport, InspectTextReader, SyntaxTree, TextCursor, TextInspect, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    CodecKind, FrameKind,
    errors::AnalyzerResult,
    ingest::flv::{FlvConfig, classify_video_header},
    lineage::{ByteBacking, LineageNode, PayloadKind},
    model::{AnalysisSession, InspectTarget, LineageLayer},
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
    transport: Option<http::Payload>,
}

/// Inspect a specific [`LineageNode`] from a [`crate::lineage::LineageStack`], preserving outer
/// enclosing boundaries so continuous Hex viewers can render nested ranges simultaneously.
pub fn inspect_lineage_node(
    session: &AnalysisSession,
    node: &LineageNode,
) -> AnalyzerResult<InspectView> {
    inspect_target_bytes(session, node.target, &node.label, node.backing.clone())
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
    inspect_target_bytes(session, layer.target, &layer.label, backing)
}

fn inspect_target_bytes(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    mut backing: ByteBacking,
) -> AnalyzerResult<InspectView> {
    let slice = match &backing {
        ByteBacking::StreamSlice { layer_range, .. } => {
            session.source.slice_bytes(layer_range.clone())?
        }
        ByteBacking::Reassembled { bytes, .. }
        | ByteBacking::Redacted { bytes }
        | ByteBacking::Http { bytes, .. } => bytes.clone(),
    };
    let (raw_bytes, tree, error_message) = match target {
        InspectTarget::FlvHeader => from_report(&slice, FLVHeader::inspect_bytes(slice.clone())),
        InspectTarget::FlvTag => {
            let context = match &backing {
                ByteBacking::StreamSlice { layer_range, .. } => {
                    session.flv_configs.at(layer_range.start)
                }
                _ => FlvConfig::default(),
            };
            inspect_flv_tag_tree(&slice, context)
        }
        InspectTarget::AnnexB | InspectTarget::IvfHeader | InspectTarget::IvfFrame => {
            framing::inspect(session, target, &slice)
        }
        InspectTarget::AacAdtsFrame => from_report(&slice, AdtsFrame::inspect_bytes(slice.clone())),
        InspectTarget::OpusHead => from_report(&slice, OpusHead::inspect_bytes(slice.clone())),
        InspectTarget::OpusPacket => from_report(&slice, OpusPacket::inspect_bytes(slice.clone())),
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
        InspectTarget::Av1Config => {
            let (tree, error) = inspect_av1_config(slice.clone());
            (slice, tree, error)
        }
        InspectTarget::Av1Obu => from_report(&slice, Av1Obu::inspect_bytes(slice.clone())),
        InspectTarget::Av1SequenceHeader => {
            from_report(&slice, Av1SequenceHeader::inspect_bytes(slice.clone()))
        }
        InspectTarget::Vp8Frame => from_report(&slice, Vp8Frame::inspect_bytes(slice.clone())),
        InspectTarget::Vp9FrameHeader => {
            let (tree, error) = framing::inspect_vp9(slice.clone());
            (slice, tree, error)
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
        InspectTarget::IsobmffBox => from_report(&slice, Mp4Box::inspect_bytes(slice.clone())),
        InspectTarget::HlsPlaylist => inspect_text_bytes::<HlsPlaylist>(&slice),
        InspectTarget::DashMpd => inspect_text_bytes::<Mpd>(&slice),
        InspectTarget::Http(kind) => http::inspect(kind, &slice),
        InspectTarget::RawBytes => match &backing {
            ByteBacking::Redacted { .. } => {
                let tree = transcript_tree(&slice);
                (slice, tree, None)
            }
            _ => (slice, SyntaxTree::default(), None),
        },
    };

    let mut payload_kind = PayloadKind::for_target(target);
    if let InspectTarget::Http(kind) = target {
        payload_kind = kind.payload_kind(&raw_bytes);
    } else if matches!(backing, ByteBacking::Redacted { .. }) {
        payload_kind = PayloadKind::TextUtf8;
    } else if payload_kind == PayloadKind::Binary && !tree.ebsp_escapes.is_empty() {
        payload_kind = PayloadKind::EbspNal;
    }

    let mut view = InspectView {
        transport: http::Payload::new(session, target, &tree),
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

fn inspect_flv_tag_tree(slice: &Bytes, config: FlvConfig) -> (Bytes, SyntaxTree, Option<String>) {
    let report = FLVTag::inspect_bytes(slice.clone());
    let mut tree = report.tree;
    let tag = match report.parsed {
        Ok(tag) => tag,
        Err(err) => return (slice.clone(), tree, Some(err.to_string())),
    };
    let payload = match &tag.body_with_filter.body {
        FLVTagBody::Video { body, .. } | FLVTagBody::Audio { body, .. }
            if !tag.tag_header.filter_enabled && !body.is_empty() =>
        {
            body
        }
        _ => return (slice.clone(), tree, None),
    };
    // Match the exact recorded slice, including optional ModEx header bytes.
    let Some(range) = wire_codec::subslice_byte_range(slice, payload) else {
        return (slice.clone(), tree, None);
    };
    let Some(node) = tree
        .nodes
        .iter()
        .find(|n| n.name() == "payload" && n.span.byte_range() == range)
    else {
        return (slice.clone(), tree, None);
    };
    let Some((child, err)) = inspect_flv_payload(tag.body_with_filter.body, config) else {
        return (slice.clone(), tree, None);
    };
    tree.mount_subtree(node.id, range.start as u32, child);
    (slice.clone(), tree, err)
}

fn trace<T, E: std::fmt::Display>(report: InspectReport<T, E>) -> (SyntaxTree, Option<String>) {
    (report.tree, report.parsed.err().map(|e| e.to_string()))
}

fn inspect_av1_config(body: Bytes) -> (SyntaxTree, Option<String>) {
    let report = Av1CodecConfigurationRecord::inspect_bytes(body);
    let obus = report.parsed.as_ref().ok().map(|r| r.config_obus.clone());
    let (mut tree, mut error) = trace(report);
    if let Some(bytes) = obus.filter(|b| !b.is_empty())
        && let Some(node) = tree.find_by_path("config_obus")
    {
        let (child, err) = trace(framing::ObuStream::inspect_bytes(bytes));
        tree.mount_subtree(node.id, node.span.start.byte, child);
        error = error.or(err);
    }
    (tree, error)
}

fn inspect_flv_payload(
    body: FLVTagBody,
    config: FlvConfig,
) -> Option<(SyntaxTree, Option<String>)> {
    Some(match body {
        FLVTagBody::Video { header, body } => {
            let (codec, kind, _, sequence, _) = classify_video_header(&header);
            if kind == FrameKind::Signaling {
                return None;
            }
            match (codec, sequence) {
                (CodecKind::H264, true) => {
                    trace(AvcDecoderConfigurationRecord::inspect_bytes(body))
                }
                (CodecKind::H264, false) => trace(AvccNaluStream::inspect_bytes_with(
                    body,
                    config.avcc_len_size,
                )),
                (CodecKind::Hevc, true) => {
                    trace(HevcDecoderConfigurationRecord::inspect_bytes(body))
                }
                (CodecKind::Hevc, false) => trace(HvccNaluStream::inspect_bytes_with(
                    body,
                    config.hvcc_len_size,
                )),
                (CodecKind::Av1, true) => inspect_av1_config(body),
                (CodecKind::Av1, false) => trace(framing::ObuStream::inspect_bytes(body)),
                (CodecKind::Vp8, false) => trace(Vp8Frame::inspect_bytes(body)),
                (CodecKind::Vp9, false) => framing::inspect_vp9(body),
                _ => return None,
            }
        }
        FLVTagBody::Audio {
            header: AudioTagHeader::Legacy(ah),
            body,
        } if ah.is_aac() && ah.is_aac_sequence_header() => {
            trace(AudioSpecificConfig::inspect_bytes(body))
        }
        FLVTagBody::Audio {
            header: AudioTagHeader::Enhanced(ex),
            body,
        } if ex.track_type.is_none() && ex.tracks.len() == 1 => {
            match (ex.tracks.values().next()?.codec, ex.packet_type) {
                (AudioFourCC::AAC, AudioPacketType::SequenceStart) => {
                    trace(AudioSpecificConfig::inspect_bytes(body))
                }
                (AudioFourCC::OPUS, AudioPacketType::SequenceStart) => {
                    trace(OpusHead::inspect_bytes(body))
                }
                (AudioFourCC::OPUS, AudioPacketType::CodedFrames) if !config.opus_multistream => {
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

        let bmff_view = inspect_layer(
            &session,
            &LineageLayer {
                label: "ftyp".into(),
                badge: "BMFF".into(),
                byte_range: ftyp_range,
                target: InspectTarget::IsobmffBox,
            },
        )
        .unwrap();
        assert_eq!(bmff_view.error_message, None);
        assert_eq!(bmff_view.payload_kind, PayloadKind::Binary);
        assert!(bmff_view.tree.nodes.len() > 3);
        assert!(bmff_view.tree.find_by_path("major_brand").is_some());

        let hls_view = inspect_layer(
            &session,
            &LineageLayer {
                label: "index.m3u8".into(),
                badge: "HLS".into(),
                byte_range: hls_range,
                target: InspectTarget::HlsPlaylist,
            },
        )
        .unwrap();
        assert_eq!(hls_view.error_message, None);
        assert_eq!(hls_view.payload_kind, PayloadKind::TextUtf8);
        assert!(hls_view.tree.nodes.len() > 3);

        let mpd_view = inspect_layer(
            &session,
            &LineageLayer {
                label: "manifest.mpd".into(),
                badge: "DASH".into(),
                byte_range: mpd_range,
                target: InspectTarget::DashMpd,
            },
        )
        .unwrap();
        assert_eq!(mpd_view.error_message, None);
        assert_eq!(mpd_view.payload_kind, PayloadKind::TextUtf8);
        assert!(mpd_view.tree.nodes.len() > 3);
    }
}
