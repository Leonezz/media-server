//! File-only MPEG video records. Keep the sample boundary intact so the codec
//! can interpret headers and configuration changes in transmission order.
mod picture;
mod vop;
use super::*;
use crate::index::parameters::ParameterQuery;
use crate::ingest::presentation::{MpegVideo, Producers};
use crate::{codecs, targets as t, units as u};
use codec_mpeg_video::{VideoError, VideoResult, h262, visual};
pub use picture::{H262Sample, indexed_h262_sample};
pub use vop::{VisualSample, indexed_visual_sample};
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
    install: install::<Producers<MpegVideo>>,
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
    install: install::<Producers<MpegVideo>>,
    create: create::<vop::Reader>,
    limit: Some(|_| None),
    configuration: None,
    syntax: &[Syntax {
        watches: &[
            "video_object_type_indication",
            "vop_time_increment_resolution",
            "vop_coding_type",
            "vop_time_increment",
        ],
        contextual_payload: |parent, field| {
            parent.desc == visual::Plane::F.coded.descriptor()
                && field.desc == visual::CodedPlane::F.macroblocks.descriptor()
        },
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
    contextual: |root, node, _| {
        (root.desc == visual::Headers::SCHEMA.root.descriptor()
            && node.desc == visual::Headers::F.bitstream.descriptor())
        .then_some(u::MPEG4_HEADERS)
    },
    mount: None,
};

fn picture_input(session: &crate::AnalysisSession, id: FrameId) -> Option<&VideoParameters> {
    let frame = session.frame(id)?;
    if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
        return None;
    }
    let [unit] = frame.sub_units.as_slice() else {
        return None;
    };
    let unit = session.sub_unit(*unit)?;
    let input = session.video_parameters(Some(id), frame.payload_range.start);
    let (kind, target) = match (frame.codec.id()?, input) {
        (codecs::MPEG2_VIDEO_ID, VideoParameters::H262(_)) => (u::MPEG2_HEADERS, t::MPEG2_HEADERS),
        (codecs::MPEG4_VISUAL_ID, VideoParameters::Vop(_)) => (u::MPEG4_HEADERS, t::MPEG4_HEADERS),
        _ => return None,
    };
    (unit.frame_id == id
        && unit.kind == kind
        && unit.inspect_target == target
        && unit.byte_range == frame.payload_range)
        .then_some(input)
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

fn failure(kind: FrameKind, error: VideoError) -> Outcome {
    let kind = if kind == FrameKind::Config {
        kind
    } else {
        FrameKind::Unit
    };
    Outcome {
        diagnosis: Some(Box::new(report(&error))),
        // A valid stream may require unsupported tools or a preceding sequence.
        // Neither is evidence of malformed bytes in this record.
        ..Outcome::new(
            kind,
            !matches!(
                error,
                VideoError::Unsupported { .. }
                    | VideoError::MissingSequence
                    | VideoError::DeferredLayer { .. }
            ),
        )
    }
}

// Only the B pictures between an I and the next I/P in decoding order
// can still reference a picture before that I. Keep at most two origins.
#[derive(Debug, Default)]
enum References {
    #[default]
    Empty,
    Intra {
        current: FrameId,
        preceding: Option<FrameId>,
    },
    Predictive {
        current: FrameId,
        anchor: Option<FrameId>,
    },
}

impl References {
    fn origin(&self) -> Option<FrameId> {
        match self {
            Self::Empty => None,
            Self::Intra { current, .. } => Some(*current),
            Self::Predictive { anchor, .. } => *anchor,
        }
    }
    fn intra(&mut self, id: FrameId) -> FrameId {
        *self = Self::Intra {
            current: id,
            preceding: self.origin(),
        };
        id
    }
    fn predictive(&mut self, id: FrameId) -> Option<FrameId> {
        let anchor = self.origin();
        *self = Self::Predictive {
            current: id,
            anchor,
        };
        anchor
    }
    // The latest transmitted I/P supplies co-located syntax for B pictures
    // even when its own pixel dependencies precede the available recording.
    fn future(&self) -> Option<FrameId> {
        match self {
            Self::Empty => None,
            Self::Intra { current, .. } | Self::Predictive { current, .. } => Some(*current),
        }
    }
    fn bidirectional(&self) -> Option<FrameId> {
        match self {
            Self::Intra {
                preceding: Some(id),
                ..
            } => Some(*id),
            _ => self.origin(),
        }
    }
}
