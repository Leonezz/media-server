//! Coordinate a cold, bounded replay without borrowing the playback cursor.
//! A display can refer to a hidden producer in a different record. Resolve
//! the original trigger explicitly and verify both identities on return.
use analyzer_core::{AnalysisSession, FrameId, MediaFrame, SourceId};
use analyzer_playback::{
    BlockProbe, DecodePurpose, DecodedVideoFrame, FrameError, PredictionError,
    dependencies::Point,
    reconstruction::Component,
    regions::{ProducerReplay, RegionProbe, RegionSource, SampleEvidence},
};

use super::PictureTarget;
use crate::errors::VideoIssue;

#[derive(Clone, Copy)]
pub(crate) struct Source {
    pub source_id: SourceId,
    pub revision: u64,
    pub selected: PictureTarget,
}

impl Source {
    pub(crate) fn dependencies(self, bit_depth: u8, replay: ProducerReplay) -> RegionSource {
        RegionSource {
            source_id: self.source_id,
            revision: self.revision,
            picture: self.selected.picture,
            bit_depth,
            trigger: self.selected.trigger,
            replay,
        }
    }
}

pub(crate) fn producer(
    session: &AnalysisSession,
    picture: analyzer_core::presentation::PictureId,
) -> Result<(&MediaFrame, PictureTarget), PredictionError> {
    let target = PictureTarget::reconstruction(session, picture)?;
    let record = session
        .frame(target.record)
        .ok_or("Missing producer record")?;
    Ok((record, target))
}

#[derive(Clone, Copy)]
pub(crate) struct Selection<C> {
    pub selected: PictureTarget,
    pub purpose: DecodePurpose,
    pub capture: C,
}

pub(crate) trait PointReplay: BlockProbe + RegionProbe + Sized {
    fn source(&self) -> Source;
    fn same_reconstruction(&self, other: &Self) -> bool;
    fn render_point(
        session: &AnalysisSession,
        target: &MediaFrame,
        display: PictureTarget,
        component: Component,
        at: Point,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DecodedVideoFrame, FrameError>;

    fn replay_point(
        session: &AnalysisSession,
        id: FrameId,
        expected: &DecodedVideoFrame,
        point: Point,
        component: Component,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<SampleEvidence, PredictionError> {
        let target = session.frame(id).ok_or("Missing sample replay target")?;
        let original = expected
            .blocks
            .as_ref()
            .and_then(|b| b.native::<Self>())
            .ok_or("Missing block observation")?;
        let source = original.source();
        if source.source_id != session.source_id
            || (source.revision != session.revision && !session.extends_revision(source.revision))
            || target.is_corrupted
            || target.is_error_propagated
            || expected.block_error.is_some()
            || expected.pts_ms != target.pts_ms
        {
            return Err("Stale or damaged sample replay target".into());
        }
        let display = PictureTarget::display(
            session,
            id,
            DecodePurpose::Preview(Some(
                source
                    .selected
                    .trigger
                    .ok_or("Reference maps are not previews")?,
            )),
        )
        .map_err(|e| e.at(id, "sample.display"))?;
        if display != source.selected {
            return Err("Sample replay refers to a different producer".into());
        }
        let at = expected
            .component_point(component, point)
            .ok_or("Point outside the displayed plane")?;
        let check = |stop: &mut dyn FnMut() -> bool| {
            if stop() {
                Err(VideoIssue::Cancelled.at(id, "sample.replay"))
            } else {
                Ok(())
            }
        };
        check(cancelled)?;
        let frame = Self::render_point(session, target, display, component, at, cancelled)?;
        let observed = frame
            .blocks
            .as_ref()
            .and_then(|b| b.native::<Self>())
            .ok_or("Missing point reconstruction")?;
        if observed.source().selected != display
            || !original.same_reconstruction(observed)
            || original.layout(point) != observed.layout(point)
            || frame.planes != expected.planes
            || frame.color != expected.color
        {
            return Err("Sample replay disagrees with the displayed picture".into());
        }
        check(cancelled)?;
        let sample = observed.sample(point, component)?;
        check(cancelled)?;
        Ok(sample)
    }
}
