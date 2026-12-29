//! File samples in decoding order. A restart stores only the effective
//! sequence at entry. Pixel references are owned by the playback decoder.
use super::*;
use crate::index::parameters::ParameterQuery;
use codec_mpeg_video::h262::{
    ColourDescription, Header, Headers,
    access::{AccessUnit, Configuration},
    codes::PictureType,
};

/// Immutable input to a whole, bounded H.262 picture record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct H262Sample {
    before: Option<Configuration>,
    anchor: Option<FrameId>,
    colour: Option<ColourDescription>,
}

impl H262Sample {
    /// An indexed picture can still expose complete slices from the retained
    /// prefix of a truncated record. Replay must use [`indexed_h262_sample`].
    pub fn for_inspection(session: &crate::AnalysisSession, id: FrameId) -> Option<&Self> {
        let frame = session.frame(id)?;
        if frame.codec != codecs::MPEG2_VIDEO
            || !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        {
            return None;
        }
        let [unit] = frame.sub_units.as_slice() else {
            return None;
        };
        let u = session.sub_unit(*unit)?;
        if u.frame_id != id
            || u.kind != u::MPEG2_HEADERS
            || u.inspect_target != t::MPEG2_HEADERS
            || u.byte_range != frame.payload_range
        {
            return None;
        }
        match session.video_parameters(Some(id), frame.payload_range.start) {
            VideoParameters::H262(input) => Some(input),
            _ => None,
        }
    }

    /// State before the first start code. An in-band sequence can supply it.
    pub fn configuration(&self) -> Option<&Configuration> {
        self.before.as_ref()
    }
    /// A leading B in an open group can require the preceding I frame.
    pub fn replay_anchor(&self) -> Option<FrameId> {
        self.anchor
    }
    pub(crate) fn colour(&self) -> Option<ColourDescription> {
        self.colour
    }
}

/// Reject a missing or partially retained extent before selecting a decoder.
pub fn indexed_h262_sample(session: &crate::AnalysisSession, id: FrameId) -> Option<&H262Sample> {
    if session.frame(id)?.is_corrupted {
        return None;
    }
    H262Sample::for_inspection(session, id)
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
        anchor: FrameId,
    },
}

impl References {
    fn latest(&self) -> Option<FrameId> {
        match self {
            Self::Empty => None,
            Self::Intra { current, .. } => Some(*current),
            Self::Predictive { anchor } => Some(*anchor),
        }
    }
    fn observe(&mut self, id: FrameId, kind: PictureType) -> Option<FrameId> {
        let latest = self.latest();
        match kind {
            PictureType::Intra => {
                *self = Self::Intra {
                    current: id,
                    preceding: latest,
                };
                Some(id)
            }
            PictureType::Predictive => {
                if let Some(anchor) = latest {
                    *self = Self::Predictive { anchor };
                }
                latest
            }
            PictureType::Bidirectional => match self {
                Self::Intra {
                    preceding: Some(id),
                    ..
                } => Some(*id),
                _ => latest,
            },
            PictureType::Reserved(_) => None,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Reader {
    config: Option<Configuration>,
    references: References,
}

impl Reader {
    fn index(&mut self, packet: Packet<'_>) -> VideoResult<Outcome> {
        let headers = Headers::decode_exact(packet.bytes)?;
        if packet.kind == FrameKind::Config {
            self.config = Some(Configuration::from_headers(&headers)?);
            return Ok(Outcome::new(FrameKind::Config, false));
        }
        if !headers
            .units()
            .iter()
            .any(|u| matches!(u.header, Header::Slice(_)))
        {
            // A header excerpt can still be inspected, but cannot bridge
            // a missing picture, an unknown matrix update or a sequence end.
            self.invalidate();
            return Ok(Outcome::new(FrameKind::Unit, false));
        }
        let plan = AccessUnit::plan(&headers, self.config.as_ref())?;
        let first = plan.first_picture();
        let kind = first.header().picture_coding_type;
        if plan.resets_references() {
            self.references = References::Empty;
        }
        let input = H262Sample {
            before: self.config.take(),
            anchor: self.references.observe(packet.id, kind),
            colour: first.configuration().display().and_then(|d| d.colour),
        };
        self.config = plan.next_configuration().cloned();
        if self.config.is_none() {
            self.references = References::Empty;
        }
        let (w, h) = first.configuration().sequence().dimensions();
        let frame = if kind == PictureType::Intra {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        Ok(Outcome {
            dimensions: Some((w.into(), h.into())),
            input: Some(VideoParameters::H262(input)),
            ..Outcome::new(frame, false)
        })
    }
}
impl AccessUnits for Reader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        packet.append(u::MPEG2_HEADERS, t::MPEG2_HEADERS, "H.262");
        let kind = packet.kind;
        let mut out = match self.index(packet) {
            Ok(out) => out,
            Err(error) => {
                self.invalidate();
                outcome(kind, Err(error))
            }
        };
        out.input.get_or_insert(VideoParameters::Missing);
        out
    }
    fn invalidate(&mut self) {
        *self = Self::default();
    }
}
