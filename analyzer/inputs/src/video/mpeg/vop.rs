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
    signal: Option<VideoSignal>,
}

impl VisualSample {
    pub fn timeline(&self) -> &Timeline {
        &self.before
    }
    pub fn replay_anchor(&self) -> Option<FrameId> {
        self.anchor
    }
    pub(crate) fn context(&self) -> Context {
        self.before
            .configuration()
            .map(Configuration::context)
            .unwrap_or_default()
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
    match picture_input(session, id)? {
        VideoParameters::Vop(input) => Some(input),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) enum Reader {
    Headers(Context),
    Pictures {
        timeline: Timeline,
        references: References,
    },
}
impl Default for Reader {
    fn default() -> Self {
        Self::Headers(Context::default())
    }
}

impl Reader {
    fn context(&self) -> Context {
        match self {
            Self::Headers(context) => *context,
            Self::Pictures { timeline, .. } => timeline
                .configuration()
                .map(Configuration::context)
                .unwrap_or_default(),
        }
    }
    fn index(&mut self, headers: &Headers, id: FrameId, kind: FrameKind) -> VideoResult<Outcome> {
        let previous = std::mem::replace(self, Self::Headers(headers.context()));
        let config = kind == FrameKind::Config;
        if config
            || !headers
                .units()
                .iter()
                .any(|u| matches!(u.header, Header::Plane(_)))
        {
            // A complete standalone VOL can initialize a following picture,
            // including the next lace. An excerpt keeps only its probe context.
            if config
                || headers
                    .units()
                    .iter()
                    .any(|u| matches!(u.header, Header::Layer(_)))
            {
                let layer = Configuration::from_headers(headers)?;
                *self = Self::Pictures {
                    timeline: Timeline::from(layer),
                    references: References::Empty,
                };
            }
            return Ok(Outcome::new(
                if config {
                    FrameKind::Config
                } else {
                    FrameKind::Unit
                },
                false,
            ));
        }
        let (mut timeline, mut references) = match previous {
            Self::Headers(_) => (Timeline::default(), References::Empty),
            Self::Pictures {
                timeline,
                references,
            } => (timeline, references),
        };
        let before = timeline.clone();
        let plan = timeline.advance(headers)?;
        if plan.resets_references() {
            references = References::Empty;
        }
        let (kind, anchor) = match plan.plane().vop_coding_type {
            CodingType::Intra => (FrameKind::VideoKey, Some(references.intra(id))),
            CodingType::Predictive => (FrameKind::VideoDelta, references.predictive()),
            CodingType::Bidirectional => (FrameKind::VideoDelta, references.bidirectional()),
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
            signal: config.signal(),
        };
        if timeline.configuration().is_some() {
            *self = Self::Pictures {
                timeline,
                references,
            };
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
        let before = self.context();
        let kind = packet.kind;
        let mut out = match Headers::decode_with_exact(packet.bytes, before) {
            Err(error) => failure(kind, error),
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
