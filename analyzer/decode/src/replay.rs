//! Walk only complete records of one track and continuity interval. The
//! provider owns its decoder and chooses the action at which to stop.
use analyzer_core::{
    AnalysisSession, FrameId, MediaFrame, SourceId, TrackId,
    presentation::{ActionKind, DecodeActionId, PictureId, Sample},
};
use analyzer_playback::{DecodePurpose, MAX_ANALYSIS_RECORDS, VideoError};

use crate::errors::VideoIssue;

pub(super) fn same_stream(a: &Sample, b: &Sample) -> bool {
    a.track == b.track
        && a.configuration == b.configuration
        && a.description == b.description
        && a.epoch == b.epoch
}

pub(super) fn start(session: &AnalysisSession, id: FrameId) -> Option<FrameId> {
    let key = session.nearest_keyframe_before(id)?;
    continuous(sample(session, key), sample(session, id)).then_some(key)
}

// A sample starts with the preceding configuration. A sequence header in
// that same sample can replace it before the first picture is decoded.
fn sample(session: &AnalysisSession, id: FrameId) -> Option<Sample> {
    let graph = session.presentation();
    let mut sample = *graph.sample_for_record(id)?;
    if let Some(first) = graph
        .actions_for_record(id)
        .find(|a| !matches!(a.kind, ActionKind::Configure(_)))
    {
        sample.configuration = first.configuration;
    }
    Some(sample)
}

fn continuous(a: Option<Sample>, b: Option<Sample>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_stream(&a, &b),
        // Elementary streams have no container samples. Their indexed
        // actions carry the configuration and the provider checks each one.
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy)]
pub(super) struct Display {
    pub trigger: DecodeActionId,
    pub picture: PictureId,
    pub producer: DecodeActionId,
    pub record: FrameId,
}

impl Display {
    /// An explicit selection never falls through to a neighbouring display.
    /// A record selection presents the last display in bitstream order.
    pub fn resolve(
        s: &AnalysisSession,
        id: FrameId,
        purpose: DecodePurpose,
    ) -> Result<Self, VideoIssue> {
        let graph = s.presentation();
        let event = match purpose {
            DecodePurpose::Preview(Some(action)) => {
                let action = graph
                    .action(action)
                    .filter(|a| a.record == id)
                    .ok_or("The selected action does not belong to this record")?;
                action.display.and_then(|event| graph.display(event))
            }
            _ => graph.displays_for_record(id).last(),
        }
        .ok_or("No display for this selection. Hidden pictures only update decoder state")?;
        let picture = event.target?;
        let producer = graph
            .picture(picture)
            .ok_or("Missing reconstruction")?
            .producer;
        let record = graph
            .action(producer)
            .ok_or("Missing producer record")?
            .record;
        Ok(Self {
            trigger: event.trigger,
            picture,
            producer,
            record,
        })
    }
}

pub(super) struct Replay<D> {
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    last: FrameId,
    decoder: D,
}

pub(super) struct Seek<'a> {
    pub session: &'a AnalysisSession,
    pub target: &'a MediaFrame,
    /// Force replay of a redisplayed picture if it must be inspected.
    pub observe_from: FrameId,
    pub bounded: bool,
}

impl Seek<'_> {
    pub fn run<D: Default>(
        self,
        cursor: &mut Option<Box<Replay<D>>>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
        mut push: impl FnMut(&mut D, &MediaFrame, &mut dyn FnMut() -> bool) -> Result<bool, VideoIssue>,
    ) -> Result<(), VideoError> {
        let Self {
            session,
            target,
            observe_from,
            bounded,
        } = self;
        let fail = |msg| VideoIssue::Invalid(msg).at(target.id, "picture.seek");
        let key = start(session, target.id).ok_or_else(|| {
            fail("Missing keyframe in this configuration and continuity interval")
        })?;
        if observe_from < key || observe_from > target.id {
            return Err(fail(
                "Reconstruction is outside the current keyframe interval",
            ));
        }
        let key_sample = sample(session, key);
        let track = session.track_frames(target.track_id);
        let first = track.partition_point(|&id| id < key);
        let end = track.partition_point(|&id| id <= target.id);
        if bounded && end.saturating_sub(first) > MAX_ANALYSIS_RECORDS {
            return Err(fail("Picture analysis replay limit exceeded"));
        }

        // Never return partially advanced state to the worker. In particular,
        // a stop inside a multi-picture sample is not a record checkpoint.
        let prior = cursor.take().filter(|r| {
            r.source == session.source_id
                && r.track == target.track_id
                && r.key == key
                && (r.revision == session.revision || session.extends_revision(r.revision))
                && r.last < observe_from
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
                decoder: D::default(),
            })
        });
        let mut interrupted = false;
        let mut stop = || {
            interrupted |= cancelled();
            interrupted
        };
        for &id in track.range(from..end) {
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "picture.replay"));
            }
            let result = (|| {
                let record = session.frame(id).ok_or("Missing picture record")?;
                if record.is_corrupted || record.is_error_propagated {
                    return Err("Damaged data. A new keyframe is required".into());
                }
                if record.codec != target.codec || !continuous(key_sample, sample(session, id)) {
                    return Err(
                        "Reference crosses a track, configuration or discontinuity boundary".into(),
                    );
                }
                push(&mut replay.decoder, record, &mut stop)
            })();
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "picture.replay"));
            }
            match result {
                Ok(true) => {}
                Ok(false) if id == target.id => return Ok(()),
                Ok(false) => return Err(fail("Incomplete prerequisite record")),
                Err(error) => {
                    if cold && id < target.id {
                        *blocked = Some(id);
                    }
                    return Err(error.at(id, "picture.decode"));
                }
            }
        }
        replay.last = target.id;
        replay.revision = session.revision;
        *cursor = Some(replay);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{
        TrackId,
        presentation::{ConfigurationId, SampleId},
    };

    #[test]
    fn references_require_a_continuous_sample_history() {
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
