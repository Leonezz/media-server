//! WebM assigns alpha to a physical VPx block. The two bitstreams use
//! independent references, but a checkpoint must advance both or neither.
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::MatroskaSession;
use analyzer_playback::{FrameError, MAX_ANALYSIS_RECORDS, VideoPlanes};
use tokio_util::bytes::Bytes;

use crate::{
    errors::VideoIssue,
    replay::{Configuration, Replay, ReplayPlan, Seek, same_interval, start},
};

// Bound independently encoded input before a fragmented source can join
// it. Each codec additionally enforces its own decoded surface budget.
const MAX_ALPHA_PACKET_BYTES: usize = 64 << 20;

#[derive(Default)]
pub(super) struct Streams<C, A> {
    pub color: C,
    alpha: Option<Box<A>>,
}

fn packet(s: &AnalysisSession, id: FrameId) -> Result<Option<Bytes>, VideoIssue> {
    let Some(sample) = s.matroska_sample(id) else {
        return Ok(None);
    };
    let Some(range) = sample.vpx_alpha()? else {
        return Ok(None);
    };
    if range.len() > MAX_ALPHA_PACKET_BYTES {
        return Err(VideoIssue::Invalid("VPx alpha packet exceeds the input budget").alpha());
    }
    s.source
        .slice_bytes(range)
        .map(Some)
        .map_err(|e| VideoIssue::from(e).alpha())
}

pub(super) fn available(s: &AnalysisSession, id: FrameId) -> bool {
    s.matroska_sample(id).is_none_or(|sample| {
        sample
            .vpx_alpha()
            .is_ok_and(|range| range.is_none_or(|r| r.len() <= MAX_ALPHA_PACKET_BYTES))
    })
}

impl<C, A: Default> Streams<C, A> {
    /// No alpha decoder or auxiliary allocation for ordinary opaque video.
    /// The caller must consume even a hidden picture to update prediction.
    pub fn alpha<T>(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        decode: impl FnOnce(&mut A, Bytes) -> Result<T, VideoIssue>,
    ) -> Result<Option<T>, VideoIssue> {
        let Some(bytes) = packet(s, id)? else {
            if self.alpha.is_some() {
                return Err(analyzer_inputs::VpxAlphaError::Missing.into());
            }
            return Ok(None);
        };
        decode(self.alpha.get_or_insert_default(), bytes)
            .map(Some)
            .map_err(VideoIssue::alpha)
    }
}

/// A color key may still have an inter-coded alpha plane. Walk earlier
/// restart candidates on this track only. Seek validates the chosen anchor,
/// configuration, interval, cancellation and record budget before replay.
pub(super) fn plan<D>(
    seek: &Seek<'_>,
    cursor: Option<&Replay<D>>,
    blocked: &mut Option<FrameId>,
    cancelled: &mut dyn FnMut() -> bool,
    independent: impl Fn(Bytes) -> Result<bool, VideoIssue>,
) -> Result<ReplayPlan<D>, FrameError> {
    let s = seek.session;
    let target = seek.target;
    let mut plan = ReplayPlan {
        configuration: Configuration::Fixed,
        anchor: None,
        fork: None,
    };
    if s.matroska_sample(target.id)
        .is_none_or(|sample| matches!(sample.vpx_alpha(), Ok(None)))
    {
        return Ok(plan);
    }
    let Some(mut key) = start(s, target.id) else {
        return Ok(plan);
    };
    let track = s.track_frames(target.track_id);
    // Count physical records on this track once. The first key and a
    // cached anchor must obey the same limit as any earlier candidate.
    let earliest = seek.goal.bounded_through(target.id).and_then(|through| {
        let end = track.partition_point(|&id| id <= through);
        track.get(end.checked_sub(MAX_ANALYSIS_RECORDS)?).copied()
    });
    let checkpoint = cursor
        .filter(|cursor| cursor.precedes(s, target.track_id, seek.observe_from))
        .map(Replay::record_bounds)
        .filter(|&(anchor, _)| {
            earliest.is_none_or(|first| anchor >= first) && same_interval(s, anchor, target.id)
        });
    loop {
        if cancelled() {
            return Err(VideoIssue::Cancelled.at(key, "picture.seek"));
        }
        if earliest.is_some_and(|first| key < first) {
            return Err(FrameError::replay_limit(target.id));
        }
        // A complete checkpoint already proved both streams up to its
        // last record. Avoid scanning the same keys on every preview.
        if let Some((anchor, last)) = checkpoint
            && (anchor..=last).contains(&key)
        {
            plan.anchor = Some(anchor);
            return Ok(plan);
        }
        let restart = packet(s, key)
            .and_then(|packet| {
                packet
                    .map(&independent)
                    .transpose()
                    .map_err(VideoIssue::alpha)
            })
            .map_err(|error| {
                if key < target.id {
                    *blocked = Some(key);
                }
                error.at(key, "webm.alpha")
            })?;
        if restart != Some(false) {
            return Ok(plan);
        }
        let pos = track.partition_point(|&id| id < key);
        let Some(previous) = pos.checked_sub(1).and_then(|index| track.get(index)) else {
            return Ok(plan);
        };
        let Some(earlier) =
            start(s, *previous).filter(|&id| id < key && same_interval(s, id, target.id))
        else {
            return Ok(plan);
        };
        key = earlier;
        plan.anchor = Some(key);
    }
}

/// Alpha uses full-range Y codes directly, without range expansion,
/// transfer functions or conversion through the color preview.
pub(super) fn attach<'a, T: Copy + Into<u16> + 'a>(
    planes: VideoPlanes,
    rows: impl Iterator<Item = &'a [T]>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<VideoPlanes, VideoIssue> {
    let mut values = Vec::with_capacity(
        planes
            .samples(analyzer_playback::reconstruction::Component::Y)
            .len(),
    );
    for row in rows {
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }
        values.extend(row.iter().copied().map(Into::into));
    }
    planes
        .with_alpha(8, values, cancelled)
        .map_err(|e| VideoIssue::from(e).alpha())
}
