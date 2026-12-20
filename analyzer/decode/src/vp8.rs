//! VP8 playback. The track owns decode order. Reference slots are updated
//! even for pictures which do not emit a display event.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, SourceId, SubUnitId, TrackId,
    presentation::{ActionKind, PictureId, Sample},
};
use analyzer_playback::regions::{PictureUse, PictureUses};
use analyzer_playback::{
    BlockMap, DecodedVideoFrame, MAX_ANALYSIS_RECORDS, VideoError, frame::YuvMatrix,
};
use vp8_decoder::Picture;

use crate::{
    errors::VideoIssue,
    video::{DecodePurpose, PictureDecoder},
};

mod blocks;
use blocks::Observation;

// The upstream decoder does not expose macroblock decisions. Share its
// tables, transforms, predictors and loop filters. The instrumented driver
// and boolean reader are tied to the exact workspace dependency version.
#[path = "../vendor/vp8-decoder/driver.rs"]
mod driver;
#[path = "../vendor/vp8-decoder/residual.rs"]
mod inverse;

#[derive(Default)]
pub(crate) struct Vp8Decoder {
    replay: Option<Box<Replay>>,
}

struct Replay {
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    last: FrameId,
    decoder: driver::Decoder,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Origin {
    record: FrameId,
    picture: PictureId,
    unit: SubUnitId,
    key: bool,
    shown: bool,
}

fn same_stream(a: &Sample, b: &Sample) -> bool {
    a.track == b.track
        && a.configuration == b.configuration
        && a.description == b.description
        && a.epoch == b.epoch
}

fn start(session: &AnalysisSession, id: FrameId) -> Option<FrameId> {
    let key = session.nearest_keyframe_before(id)?;
    let graph = session.presentation();
    same_stream(graph.sample_for_record(key)?, graph.sample_for_record(id)?).then_some(key)
}

impl PictureDecoder for Vp8Decoder {
    fn supports_thumbnail(&self, session: &AnalysisSession, id: FrameId) -> bool {
        session.presentation().has_display(id) == Some(true)
            && start(session, id).is_some()
            && session
                .frame(id)
                .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
    }

    fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<PictureUses> {
        Some(self.scan(s, id, cancelled))
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, VideoError> {
        let output = self.advance(
            session,
            target,
            Request::Display(purpose),
            cancelled,
            blocked,
        )?;
        output.display.ok_or_else(|| {
            VideoIssue::Invalid("Invisible VP8 picture updates references only")
                .at(target.id, "vp8.output")
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Request {
    Display(DecodePurpose),
    References,
}

#[derive(Default)]
struct Output {
    display: Option<DecodedVideoFrame>,
    usage: Option<PictureUse>,
}

impl Vp8Decoder {
    fn scan(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> PictureUses {
        let target = s
            .frame(id)
            .ok_or_else(|| VideoIssue::Invalid("Missing VP8 record").at(id, "vp8.scan"))?;
        let result = self.advance(s, target, Request::References, cancelled, &mut None)?;
        let usage = result.usage.ok_or_else(|| {
            VideoIssue::Invalid("Missing VP8 reference evidence").at(id, "vp8.scan")
        })?;
        Ok(vec![usage])
    }

    fn advance(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        request: Request,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<Output, VideoError> {
        let failure = |msg| VideoIssue::Invalid(msg).at(target.id, "vp8.seek");
        let key = start(session, target.id).ok_or_else(|| {
            failure("Missing VP8 keyframe in this configuration and continuity interval")
        })?;
        let track = session.track_frames(target.track_id);
        let first = track.partition_point(|&id| id < key);
        let end = track.partition_point(|&id| id <= target.id);
        if matches!(
            request,
            Request::References | Request::Display(DecodePurpose::Analysis)
        ) && end.saturating_sub(first) > MAX_ANALYSIS_RECORDS
        {
            return Err(failure("VP8 analysis replay limit exceeded"));
        }

        // Never return a partially advanced reference set to the worker.
        let prior = self.replay.take().filter(|r| {
            r.source == session.source_id
                && r.track == target.track_id
                && r.key == key
                && (r.revision == session.revision || session.extends_revision(r.revision))
                && r.last < target.id
        });
        let cold = prior.is_none();
        let from = prior
            .as_ref()
            .map_or(first, |r| track.partition_point(|&id| id <= r.last));
        let mut replay = prior.unwrap_or_else(|| {
            Box::new(Replay {
                source: session.source_id,
                revision: session.revision,
                track: target.track_id,
                key,
                last: key,
                decoder: driver::Decoder::default(),
            })
        });
        let mut interrupted = false;
        let mut stop = || {
            interrupted |= cancelled();
            interrupted
        };
        let mut output = Output::default();
        for &id in track.range(from..end) {
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "vp8.replay"));
            }
            let selected = (id == target.id).then_some(request);
            let result = replay.push(session, id, selected, &mut stop);
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "vp8.replay"));
            }
            match result {
                Ok(picture) => output = picture,
                Err(error) => {
                    if cold && id < target.id {
                        *blocked = Some(id);
                    }
                    return Err(error.at(id, "vp8.decode"));
                }
            }
        }
        replay.last = target.id;
        replay.revision = session.revision;
        self.replay = Some(replay);
        Ok(output)
    }
}

impl Replay {
    fn push(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        selected: Option<Request>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Output, VideoIssue> {
        let record = s.frame(id).ok_or("Missing VP8 record")?;
        if record.is_corrupted || record.is_error_propagated {
            return Err(VideoIssue::Invalid(
                "VP8 data is damaged. A new keyframe is required",
            ));
        }
        let graph = s.presentation();
        let key = graph
            .sample_for_record(self.key)
            .ok_or("Missing VP8 keyframe sample")?;
        let sample = graph.sample_for_record(id).ok_or("Missing VP8 sample")?;
        if !same_stream(key, sample) || record.codec != analyzer_inputs::codecs::VP8 {
            return Err(
                "VP8 reference crosses a track, configuration or discontinuity boundary".into(),
            );
        }
        let mut actions = graph.actions_for_record(id);
        let action = actions.next().ok_or("Missing VP8 reconstruction")?;
        let (ActionKind::Reconstruct(picture), [unit], None) =
            (action.kind, action.units.as_slice(), actions.next())
        else {
            return Err("Unresolved VP8 picture".into());
        };
        let unit = s
            .sub_unit(*unit)
            .filter(|u| u.kind == analyzer_inputs::units::VP8_FRAME && u.frame_id == id)
            .ok_or("Missing VP8 payload")?;
        let origin = Origin {
            record: id,
            picture,
            unit: unit.id,
            key: record.kind == FrameKind::VideoKey,
            shown: action.display.is_some(),
        };
        let bytes = s.source.slice_bytes(unit.byte_range.clone())?;
        let mut observation = match selected {
            Some(Request::References) => Some(Observation::new(origin, false)),
            Some(Request::Display(purpose))
                if origin.shown && purpose != DecodePurpose::Thumbnail =>
            {
                Some(Observation::new(origin, purpose == DecodePurpose::Preview))
            }
            _ => None,
        };
        let output = self
            .decoder
            .decode(&bytes, origin, &mut observation, cancelled)?;
        if selected == Some(Request::References) {
            let map = observation.ok_or("Missing VP8 reference evidence")?;
            return Ok(Output {
                display: None,
                usage: Some(map.usage()?),
            });
        }
        let display = match (output, selected) {
            (Some(picture), Some(Request::Display(_))) => {
                Some(display(record, picture, observation))
            }
            _ => None,
        };
        Ok(Output {
            display,
            usage: None,
        })
    }
}

fn display(
    record: &MediaFrame,
    picture: Picture<'_>,
    observation: Option<Observation>,
) -> DecodedVideoFrame {
    fn plane(src: &[u8], stride: usize, width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(width as usize * height as usize);
        for row in src.chunks_exact(stride).take(height as usize) {
            out.extend_from_slice(&row[..width as usize]);
        }
        out
    }
    let (width, height) = (picture.width, picture.height);
    let (cw, ch) = (picture.chroma_width(), picture.chroma_height());
    DecodedVideoFrame {
        blocks: observation.map(|o| BlockMap::new(o.into_map(width, height))),
        block_error: None,
        source_bit_depth: 8,
        matrix: YuvMatrix::Bt601,
        width,
        height,
        y_plane: plane(picture.y, picture.y_stride, width, height),
        u_plane: plane(picture.u, picture.uv_stride, cw, ch),
        v_plane: plane(picture.v, picture.uv_stride, cw, ch),
        pts_ms: record.pts_ms,
        label: format!("{} (VP8)", record.summary),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::presentation::{ConfigurationId, SampleId};

    #[test]
    fn vp8_references_require_a_continuous_sample_history() {
        let a = Sample {
            id: SampleId(0),
            record: FrameId(0),
            track: TrackId(1),
            epoch: Some(2),
            description: Some(3),
            configuration: Some(ConfigurationId(4)),
        };
        let b = Sample {
            id: SampleId(1),
            record: FrameId(1),
            ..a
        };
        assert!(same_stream(&a, &b));
        for other in [
            Sample {
                track: TrackId(2),
                ..b
            },
            Sample {
                epoch: Some(3),
                ..b
            },
            Sample {
                description: Some(4),
                ..b
            },
            Sample {
                configuration: None,
                ..b
            },
            Sample {
                configuration: Some(ConfigurationId(5)),
                ..b
            },
        ] {
            assert!(!same_stream(&a, &other));
        }
    }
}
