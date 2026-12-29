//! A lightweight header context survives unsupported coding tools. Only a
//! fully planned, bounded VOP may supply a playback restart.
use super::*;
use std::sync::Arc;
use visual::{
    CodingType, Context, Header, Headers, VideoSignal,
    access::{Configuration, Timeline},
};

/// Decoder input at the start of one coded Visual sample. No pixels or
/// references are retained by the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualSample {
    before: Timeline,
    anchor: Option<FrameId>,
    future: Option<FrameId>,
    signal: Option<VideoSignal>,
}

impl VisualSample {
    pub fn timeline(&self) -> &Timeline {
        &self.before
    }
    pub fn replay_anchor(&self) -> Option<FrameId> {
        self.anchor
    }
    /// Co-located I/P picture for B-VOP syntax, independent of pixel replay.
    pub fn future_reference(&self) -> Option<FrameId> {
        self.future
    }
    pub fn for_inspection(session: &crate::AnalysisSession, id: FrameId) -> Option<&Self> {
        match picture_input(session, id)? {
            VideoParameters::Vop(input) => Some(input),
            _ => None,
        }
    }
    pub(crate) fn context(&self) -> Context {
        self.before.context()
    }
    pub(crate) fn signal(&self) -> Option<VideoSignal> {
        self.signal
    }
}

/// Only a retained, whole picture can be replayed. A missing anchor
/// remains distinguishable from malformed syntax or a partial record.
pub fn indexed_visual_sample(
    session: &crate::AnalysisSession,
    id: FrameId,
) -> Option<&VisualSample> {
    if session.frame(id)?.is_corrupted {
        return None;
    }
    VisualSample::for_inspection(session, id)
}

#[derive(Debug, Default)]
pub(super) struct Reader {
    timeline: Timeline,
    references: References,
}

impl Reader {
    fn index(&mut self, headers: &Headers, id: FrameId, kind: FrameKind) -> VideoResult<Outcome> {
        let before = std::mem::replace(&mut self.timeline, Timeline::after_gap(headers.context()));
        let mut references = std::mem::take(&mut self.references);
        if kind == FrameKind::Config {
            self.timeline = Timeline::from(Configuration::from_headers(headers)?);
            return Ok(Outcome::new(FrameKind::Config, false));
        }
        if !headers
            .units()
            .iter()
            .any(|u| matches!(u.header, Header::Plane(_)))
        {
            if let Some(layer) = Configuration::in_band(headers)? {
                self.timeline = Timeline::from(layer);
            }
            return Ok(Outcome::new(FrameKind::Unit, false));
        }
        let mut timeline = before.clone();
        let plan = timeline.advance(headers)?;
        if plan.resets_references() {
            references = References::Empty;
        }
        let (kind, anchor, future) = match plan.plane().vop_coding_type {
            CodingType::Intra => (FrameKind::VideoKey, Some(references.intra(id)), None),
            CodingType::Predictive => (FrameKind::VideoDelta, references.predictive(id), None),
            // The current Visual decoder needs both anchors. H.262 can
            // also reconstruct backward-only pictures following a lone I.
            CodingType::Bidirectional => (
                FrameKind::VideoDelta,
                match references {
                    References::Intra { preceding, .. } => preceding,
                    _ => references.bidirectional(),
                },
                references.future(),
            ),
            CodingType::Sprite => {
                return Err(VideoError::Unsupported {
                    field: "vop_coding_type",
                    value: u8::from(CodingType::Sprite).into(),
                });
            }
        };
        let config = plan.configuration();
        let (w, h) = config.combined().dimensions();
        let input = VisualSample {
            before,
            anchor,
            future,
            signal: config.signal(),
        };
        if timeline.configuration().is_some() {
            self.timeline = timeline;
            self.references = references;
        }
        Ok(Outcome {
            dimensions: Some((w.into(), h.into())),
            input: Some(VideoParameters::Vop(Arc::new(input))),
            ..Outcome::new(kind, false)
        })
    }
}
impl AccessUnits for Reader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        packet.append(u::MPEG4_HEADERS, t::MPEG4_HEADERS, "MPEG-4 Visual");
        let before = self.timeline.context();
        let kind = packet.kind;
        let mut out = match Headers::decode_with_exact(packet.bytes, before) {
            Err(error) => {
                self.invalidate();
                failure(kind, error)
            }
            Ok(headers) => match self.index(&headers, packet.id, kind) {
                Ok(out) => out,
                // A missing layer after successful header parsing only
                // limits replay. Missing bits in the parser remain damage.
                Err(error @ (VideoError::Missing { .. } | VideoError::Limit { .. })) => Outcome {
                    damaged: false,
                    ..failure(kind, error)
                },
                Err(error) => failure(kind, error),
            },
        };
        out.input.get_or_insert(VideoParameters::Visual(before));
        out
    }
    fn invalidate(&mut self) {
        *self = Self::default();
    }
}
