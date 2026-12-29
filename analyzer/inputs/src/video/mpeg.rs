//! File-only MPEG video records. Keep the sample boundary intact so the codec
//! can interpret headers and configuration changes in transmission order.
mod picture;
use super::*;
use crate::ingest::presentation::{H262 as H262Pictures, Producers};
use crate::{codecs, targets as t, units as u};
use analyzer_core::{AnalyzerResult, RecordContext, presentation::PresentationIndex};
use codec_mpeg_video::{VideoError, VideoResult, h262, visual};
pub use picture::{H262Sample, indexed_h262_sample};
use wire_codec::{InspectReport, WireDecode, WireDecodeWith, WireInspect, WireInspectWith};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

pub(crate) fn mpeg_headers(codec: &CodecKind) -> bool {
    matches!(
        codec.id(),
        Some(codecs::MPEG2_VIDEO_ID | codecs::MPEG4_VISUAL_ID)
    )
}

pub(super) const H262: Binding = Binding {
    codec: codecs::MPEG2_VIDEO,
    common: None,
    install: install::<Producers<H262Pictures>>,
    create: create::<picture::Reader>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[Syntax {
        watches: &[
            "picture_coding_type",
            "temporal_reference",
            "picture_structure",
            "progressive_sequence",
        ],
        contextual_payload: |parent, field| {
            parent.desc == h262::Unit::F.slice.descriptor()
                && field.desc == h262::Payload::F.range.descriptor()
        },
        ..Syntax::new(t::MPEG2_HEADERS, "H.262", RecordRole::Video, h262_trace)
    }],
    unit: |kind| {
        (kind == u::MPEG2_HEADERS).then_some(UnitProfile {
            badge: "H.262",
            role: UnitRole::Video,
        })
    },
    roots: &["sample_data", "headers"],
    sample: |raw, _, ctx| h262_trace(raw, ctx.current()),
    contextual: |root, node, _| {
        (root.desc == h262::Headers::SCHEMA.root.descriptor()
            && node.desc == h262::Headers::F.bitstream.descriptor())
        .then_some(u::MPEG2_HEADERS)
    },
    mount: None,
};

pub(super) const VISUAL: Binding = Binding {
    codec: codecs::MPEG4_VISUAL,
    common: None,
    install: install::<HeadersOnly>,
    create: create::<VisualReader>,
    limit: None,
    configuration: None,
    syntax: &[Syntax {
        watches: &[
            "video_object_type_indication",
            "vop_time_increment_resolution",
            "vop_coding_type",
            "vop_time_increment",
        ],
        ..Syntax::new(
            t::MPEG4_HEADERS,
            "MPEG-4 Visual",
            RecordRole::Video,
            visual_trace,
        )
    }],
    unit: |kind| {
        (kind == u::MPEG4_HEADERS).then_some(UnitProfile {
            badge: "MPEG-4 Visual",
            role: UnitRole::Video,
        })
    },
    roots: &["sample_data", "headers"],
    sample: |raw, _, ctx| visual_trace(raw, ctx.current()),
    contextual: |_, _, _| None,
    mount: None,
};

// Keep the codec identity reserved without claiming picture production,
// reference lists, random access or a decoder configuration action.
#[derive(Debug, Clone, Default)]
struct HeadersOnly;
impl VideoAnalyzer for HeadersOnly {
    fn observe(
        &mut self,
        _: RecordContext<'_>,
        _: &mut PresentationIndex,
    ) -> AnalyzerResult<Option<FrameId>> {
        Ok(None)
    }
}

fn report(error: &VideoError) -> DiagnosticReport {
    DiagnosticReport::capture(error).with_fallback(error.diagnostic_or("mpeg_video.header"))
}

fn inspected<T>(r: InspectReport<T, VideoError>) -> Trace {
    (
        r.tree,
        r.parsed.err().map(|error| report(&error).to_string()),
    )
}
fn h262_trace(raw: Bytes, _: &VideoParameters) -> Trace {
    inspected(h262::Headers::inspect_bytes(raw))
}
fn visual_trace(raw: Bytes, before: &VideoParameters) -> Trace {
    inspected(visual::Headers::inspect_bytes_with(raw, before.visual()))
}

fn outcome(kind: FrameKind, result: VideoResult<()>) -> Outcome {
    let kind = if kind == FrameKind::Config {
        kind
    } else {
        FrameKind::Unit
    };
    Outcome {
        diagnosis: result.as_ref().err().map(|error| Box::new(report(error))),
        // A valid stream may require unsupported tools or a preceding sequence.
        // Neither is evidence of malformed bytes in this record.
        ..Outcome::new(
            kind,
            result.is_err_and(|e| {
                !matches!(
                    e,
                    VideoError::Unsupported { .. } | VideoError::MissingSequence
                )
            }),
        )
    }
}

#[derive(Debug, Default)]
struct VisualReader {
    context: visual::Context,
}
impl AccessUnits for VisualReader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        packet.append(u::MPEG4_HEADERS, t::MPEG4_HEADERS, "MPEG-4 Visual");
        let before = self.context;
        let result = visual::Headers::decode_with_exact(packet.bytes, before)
            .map(|parsed| self.context = parsed.context());
        Outcome {
            input: Some(VideoParameters::Visual(before)),
            ..outcome(packet.kind, result)
        }
    }

    fn invalidate(&mut self) {
        self.context = visual::Context::default();
    }
}
