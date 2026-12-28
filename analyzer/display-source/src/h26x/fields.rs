//! AVC complementary fields can comprise one reconstruction in two access
//! units. Keep both clocks and byte owners through submission. Only a backend
//! that returns an interleaved surface for both fields can use this plan.
use analyzer_core::{AnalysisSession, FrameId, PictureReferences, model::SampleRows};
use analyzer_inputs::Movie;
use analyzer_playback::{MAX_ANALYSIS_RECORDS, PlaneLayout};

use super::{FrameScan, Picture};
use crate::{Description, MAX_REPLAY_BYTES, Request, Sample, SamplePlan};

fn references_available(
    session: &AnalysisSession,
    picture: &PictureReferences,
    anchor: FrameId,
    [owner, continuation]: [FrameId; 2],
) -> Option<()> {
    let first = picture.slices.first()?.field.as_ref()?;
    let last = picture.slices.last()?.field.as_ref()?;
    if first.rows == last.rows || last.rows == SampleRows::Frame || first.poc >= last.poc {
        return None;
    }
    for slice in &picture.slices {
        let field = slice.field.as_ref()?;
        let source = session.sub_unit(slice.sub_unit_id)?.frame_id;
        let expected = if source == owner {
            first.rows
        } else if source == continuation {
            last.rows
        } else {
            return None;
        };
        if field.rows != expected {
            return None;
        }
        for (list, targets) in slice.lists.iter().zip(&field.targets) {
            for (i, &reference) in list.iter().enumerate() {
                let id = reference?;
                // Only the second field can reference the first field of
                // this very picture. Other dependencies precede the pair.
                let from_first =
                    id == owner && source == continuation && *targets.get(i)? == Some(first.rows);
                if !from_first && !(anchor..owner).contains(&id) {
                    return None;
                }
            }
        }
    }
    Some(())
}

impl<'a> Request<'a> {
    /// Cold replay for decoders accepting two physical AVC samples per
    /// display. A prefix ending on a single field is never submitted.
    pub fn avc_field_batch(
        &self,
        following: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<[Sample; 2]>> {
        let session = self.session;
        // Require the original ISO clocks, including exact field duration.
        if !matches!(self.description, Description::Iso(_))
            || !matches!(&self.key.format, b"avc1" | b"avc3")
        {
            return None;
        }
        let layout = Picture::at(session, self.target)?;
        let ((PlaneLayout::Yuv420, _), FrameScan::AvcFieldPair(_)) =
            (layout.components?, layout.scan?)
        else {
            return None;
        };
        let ids = session.track_frames(self.key.track);
        let start = ids.partition_point(|&id| id < self.anchor);
        let target = ids.partition_point(|&id| id < self.target);
        let required = target.checked_sub(start)?.checked_add(2)?;
        if required > MAX_ANALYSIS_RECORDS
            || !required.is_multiple_of(2)
            || ids.get(start) != Some(&self.anchor)
            || ids.get(target) != Some(&self.target)
        {
            return None;
        }
        let limit = (required / 2)
            .saturating_add(following)
            .min(MAX_ANALYSIS_RECORDS / 2);
        let mut remaining = MAX_REPLAY_BYTES;
        let mut pairs = Vec::with_capacity(limit);
        let mut records = ids.range(start..ids.len()).copied();
        for _ in 0..limit {
            if cancelled() {
                return None;
            }
            let (Some(owner), Some(next)) = (records.next(), records.next()) else {
                break;
            };
            if owner > self.target && session.nearest_keyframe_before(owner) != Some(self.anchor) {
                break;
            }
            let Some([first, second]) = self.avc_pair([owner, next], &layout, &mut remaining)
            else {
                break;
            };
            let Some(first) = first.read() else { break };
            if cancelled() {
                return None;
            }
            let Some(second) = second.read() else { break };
            pairs.push([first, second]);
        }
        (pairs.len() >= required / 2 && !cancelled()).then_some(pairs)
    }

    fn avc_pair(
        &self,
        ids @ [owner, next]: [FrameId; 2],
        layout: &Picture,
        remaining: &mut usize,
    ) -> Option<[SamplePlan<'a>; 2]> {
        let session = self.session;
        let current = Picture::at(session, owner)?;
        let graph = session.presentation();
        if current.components != layout.components
            || current.scan != layout.scan
            || current.profile != layout.profile
            || current.size != layout.size
            || (owner == self.anchor && !current.independent)
            || session.picture_continuation(owner) != Some(next)
            || graph.has_display(owner) != Some(true)
            || graph.has_display(next) != Some(false)
        {
            return None;
        }
        references_available(
            session,
            session.picture_references(owner)?,
            self.anchor,
            ids,
        )?;
        let first = session.frame(owner)?;
        let second = session.frame(next)?;
        for frame in [first, second] {
            if frame.codec != first.codec || session.sample_binding(frame) != self.key.binding {
                return None;
            }
        }
        let a = session.mp4_record(owner)?.clock()?;
        let b = session.mp4_record(next)?.clock()?;
        let start = self.description.timestamps(session, owner)?;
        let end = self.description.timestamps(session, next)?;
        if a.duration == 0
            || b.duration == 0
            || a.timescale != b.timescale
            || a.dts.checked_add(u64::from(a.duration))? != b.dts
            || a.pts() + i128::from(a.duration) != b.pts()
            || start.0 >= end.0
            || start.1? >= end.1?
        {
            return None;
        }
        let mut available = *remaining;
        let plans = [
            self.plan_sample(first, start, &mut available)?,
            self.plan_sample(second, end, &mut available)?,
        ];
        *remaining = available;
        Some(plans)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::Inputs;

    #[test]
    fn reserve_both_fields_before_reading_either() {
        let data = include_bytes!("../../tests/support/avc-fields.mp4").as_slice();
        let s = Inputs::from_bytes("fields.mp4", data.into(), None).unwrap();
        let ids = s
            .frames
            .iter()
            .find_map(|f| s.picture_continuation(f.id).map(|second| [f.id, second]))
            .unwrap();
        let request = Request::new(&s, ids[0]).unwrap();
        let layout = Picture::at(&s, ids[0]).unwrap();
        let total: usize = ids
            .iter()
            .map(|&id| s.frame(id).unwrap().payload_range.len())
            .sum();
        let mut remaining = total - 1;
        assert!(request.avc_pair(ids, &layout, &mut remaining).is_none());
        assert_eq!(remaining, total - 1);
        remaining = total;
        assert!(request.avc_pair(ids, &layout, &mut remaining).is_some());
        assert_eq!(remaining, 0);
    }
}
