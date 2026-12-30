//! Decide cuts before committing the next sample. Lookahead affects the old
//! tail only on a continuous track. A real gap is represented by the next tfdt.
use super::CmafSegmenter;
use crate::mux::{Boundary, PendingSample, Track};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cut {
    Keep,
    Part,
    Segment { gap: bool },
}

impl CmafSegmenter {
    pub(super) fn plan(&self, next: &PendingSample) -> Cut {
        let mux = &self.mux;
        let segment = &self.segment;
        let cfg = &self.config;
        let sample = &next.sample;
        let dts = sample.dts_ns;
        let full = mux.exceeds_payload_limit(next, segment.bytes);
        let trun_split = mux.incompatible_trun_version(next);
        let run_start = if !mux.initialized() {
            mux.video
                .samples
                .iter()
                .chain(&mux.audio.samples)
                .rev()
                .find(|s| s.gap_before)
                .map(|s| s.dts_ns)
                .or_else(|| mux.first_ns())
        } else {
            mux.first_ns()
        };
        // Until both configurations arrive only one track can be buffered.
        // A timestamp hole does not use any of its media-duration budget.
        if !mux.ready()
            && !full
            && !trun_split
            && (sample.gap_before
                || cfg.max_segment_duration_ns == 0
                || run_start.is_none_or(|start| {
                    dts.saturating_sub(start)
                        .saturating_add(next.track.step_ns())
                        <= cfg.max_segment_duration_ns
                }))
        {
            return Cut::Keep;
        }
        let first = if segment.parts.is_empty() {
            let Some(first) = run_start else {
                return Cut::Keep;
            };
            first
        } else {
            mux.base_ns.unwrap_or(0).saturating_add(segment.start_ns)
        };
        let elapsed = dts.saturating_sub(first);
        let projected = elapsed.saturating_add(next.track.step_ns());
        let ceiling = cfg.max_segment_duration_ns > 0 && projected > cfg.max_segment_duration_ns;
        // A hard cut still has lookahead when the buffered video already
        // reaches the next DTS. A real source gap always starts a new run.
        let overrun = cfg.max_segment_duration_ns > 0
            && elapsed > cfg.max_segment_duration_ns
            && !(matches!(next.track, Track::Video { .. }) && mux.video_tail_covers(dts));
        let gap = (sample.gap_before || overrun) && !self.peer_covers(next);
        if gap || ceiling || full {
            return Cut::Segment { gap };
        }
        if trun_split {
            return Cut::Part;
        }
        // A track still catching up inside an already-published or post-gap
        // peer interval must buffer until media advances past the frontier.
        if self.catching_up(next) {
            return Cut::Keep;
        }
        let part_due = mux.span_ns(dts) >= cfg.part_target_duration_ns;
        match next.track {
            Track::Video { .. } => {
                let has_video = !segment.parts.is_empty() || !mux.video.samples.is_empty();
                let resume = mux.video_cadence.last_ns.is_some()
                    && mux.video.samples.is_empty()
                    && (!segment.parts.is_empty()
                        || mux.audio.samples.first().is_some_and(|s| s.dts_ns < dts));
                // A video keyframe recovers a non-sync video start only.
                // It cannot replenish a Layer III bit reservoir.
                let recovery = segment.parts.first().is_some_and(|part| {
                    part.tracks
                        .video
                        .is_none_or(|span| !span.starts_with_sync_sample)
                }) && elapsed > 0;
                if sample.is_sync
                    && (resume || recovery || (has_video && elapsed >= cfg.min_segment_duration_ns))
                {
                    Cut::Segment { gap: false }
                } else if !mux.video.samples.is_empty() && (part_due || sample.gap_before) {
                    Cut::Part
                } else {
                    Cut::Keep
                }
            }
            Track::Audio { .. } => {
                if mux.video_cfg.is_none() && projected > cfg.target_segment_duration_ns {
                    return Cut::Segment { gap: false };
                }
                // Before the first video sample, keep the initial audio with
                // the first IDR, up to the same hard limits as every segment.
                let silent = mux.video_cadence.last_ns.map_or(
                    mux.video_cfg.is_none() || self.msn > 0,
                    |last| {
                        dts.saturating_sub(last)
                            >= cfg.part_target_duration_ns.max(mux.video_cadence.step_ns())
                    },
                );
                // A local audio gap starts a new audio run. Let the next
                // video DTS bound the pending video tail while it is active.
                if silent && (part_due || sample.gap_before) {
                    Cut::Part
                } else {
                    Cut::Keep
                }
            }
        }
    }

    /// Audio can cross a video cut only while the incoming picture advances
    /// the published frontier. A forced cut during catch-up must release it.
    pub(super) fn cut_boundary<'a>(&self, next: &'a PendingSample) -> Boundary<'a> {
        if matches!(next.track, Track::Video { .. }) && !self.catching_up(next) {
            self.mux.video_cut(next)
        } else {
            Boundary::before(next)
        }
    }

    fn catching_up(&self, next: &PendingSample) -> bool {
        let mux = &self.mux;
        let segment = &self.segment;
        let dts = next.sample.dts_ns;
        let frontier_ns = mux
            .base_ns
            .map(|base| {
                base.saturating_add(segment.end_ns.max(self.previous_end_ns.unwrap_or_default()))
            })
            .into_iter()
            .chain(
                (segment.parts.is_empty() && segment.discontinuity)
                    .then(|| {
                        [mux.video.samples.first(), mux.audio.samples.first()]
                            .into_iter()
                            .flatten()
                            .map(|s| s.dts_ns)
                            .max()
                    })
                    .flatten(),
            )
            .max();
        frontier_ns.is_some_and(|frontier| {
            dts < frontier
                || (dts == frontier
                    && matches!(next.track, Track::Video { .. })
                    && !mux.video.samples.is_empty())
        })
    }

    fn peer_covers(&self, next: &PendingSample) -> bool {
        let dts = next.sample.dts_ns;
        if !self.segment.parts.is_empty()
            && self
                .mux
                .base_ns
                .unwrap_or(0)
                .saturating_add(self.segment.end_ns)
                >= dts
        {
            return true;
        }
        match next.track {
            Track::Video { .. } => self.mux.audio_end_ns().is_some_and(|end| end >= dts),
            Track::Audio { .. } => {
                self.mux.video_cadence.last_ns.is_some_and(|last| {
                    last.saturating_add(self.mux.video_cadence.step_ns()) >= dts
                })
            }
        }
    }
}
