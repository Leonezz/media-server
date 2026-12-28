//! Access to the continuous run containing a requested audio sample.
//! Framing and provenance come from the session. Each codec decides which
//! earlier bytes or reconstructed blocks it needs from that run.
use std::ops::Range;

use analyzer_core::{
    AnalysisSession, ByteBacking, CodecId, FrameKind, InspectView, MediaFrame, SampleBinding,
    SourceId, SubUnit, TrackId,
};
use analyzer_playback::{AudioOrigin, FrameError, MAX_ANALYSIS_RECORDS};
use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, SyntaxTree};

use crate::errors::AudioIssue;

// Match the bound used when collecting a demuxed packet for playback.
pub(super) const MAX_PACKET_BYTES: usize = 1024 * 1024;

pub(super) fn check(cancelled: &mut dyn FnMut() -> bool) -> Result<(), AudioIssue> {
    if cancelled() {
        Err(AudioIssue::Cancelled)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Position {
    source: SourceId,
    revision: u64,
    track: TrackId,
    binding: SampleBinding,
    index: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Continuity {
    CodedOrder,
    SampleClock,
}

pub(super) struct Access<'a> {
    continuity: Continuity,
    pub session: &'a AnalysisSession,
    pub frame: &'a MediaFrame,
    pub position: Position,
}

impl<'a> Access<'a> {
    pub fn new(
        session: &'a AnalysisSession,
        frame: &'a MediaFrame,
        codec: CodecId,
    ) -> Result<Self, AudioIssue> {
        if frame.kind != FrameKind::Audio || frame.codec.id() != Some(codec) {
            return Err(AudioIssue::Unsupported(
                "Expected an audio access unit for this decoder",
            ));
        }
        let ids = session.track_frames(frame.track_id);
        let index = ids.partition_point(|&id| id < frame.id);
        if ids.get(index) != Some(&frame.id) {
            return Err(AudioIssue::InvalidUnit);
        }
        let position = Position {
            source: session.source_id,
            revision: session.revision,
            track: frame.track_id,
            binding: session.sample_binding(frame),
            index,
        };
        Ok(Self {
            session,
            frame,
            position,
            continuity: Continuity::SampleClock,
        })
    }

    /// An edit can leave time between two consecutive coded blocks. Codecs
    /// whose overlap follows bitstream order can keep it across that edit.
    /// Explicit discontinuities, damage and clock resets still break the run.
    pub fn in_coded_order(mut self) -> Self {
        self.continuity = Continuity::CodedOrder;
        self
    }

    pub fn bytes(&self) -> Result<Bytes, AudioIssue> {
        // Includes the largest single sync frame and every supported padded Layer III frame.
        self.bounded_bytes(4096)
    }

    pub fn bounded_bytes(&self, limit: usize) -> Result<Bytes, AudioIssue> {
        if self.frame.is_corrupted || self.frame.is_error_propagated {
            return Err(AudioIssue::Damaged);
        }
        let data = self.session.sample_bytes(self.frame, limit)?;
        if data.is_empty() {
            return Err(AudioIssue::Damaged);
        }
        Ok(data)
    }

    pub fn follows(&self, previous: Position) -> bool {
        self.position.source == previous.source
            && (self.session.revision == previous.revision
                || self.session.extends_revision(previous.revision))
            && self.position.track == previous.track
            && self.position.binding == previous.binding
            && self.position.index == previous.index + 1
            && self.prior(1).is_ok_and(|prior| prior.is_some())
    }

    /// Read a preceding *physical* record. Only contiguous positions on this
    /// track may be counted as reservoir slots. A clock hole is not a start.
    pub fn prior(&self, distance: usize) -> Result<Option<Self>, AudioIssue> {
        if distance > MAX_ANALYSIS_RECORDS {
            return Err(AudioIssue::History(self.frame.id.0));
        }
        let Some(index) = self.position.index.checked_sub(distance) else {
            return Ok(None);
        };
        let ids = self.session.track_frames(self.position.track);
        let frame = self
            .session
            .frame(ids[index])
            .ok_or(AudioIssue::InvalidUnit)?;
        if frame.kind != FrameKind::Audio
            || frame.codec != self.frame.codec
            || self.session.sample_binding(frame) != self.position.binding
        {
            return Ok(None);
        }
        if distance > 0 {
            let next = self
                .session
                .frame(ids[index + 1])
                .ok_or(AudioIssue::InvalidUnit)?;
            if !continuous(self.session, frame, next, self.continuity) {
                return Err(AudioIssue::History(next.id.0));
            }
        }
        Ok(Some(Self {
            session: self.session,
            continuity: self.continuity,
            frame,
            position: Position {
                index,
                ..self.position
            },
        }))
    }

    pub fn origins(&self, bits: Range<usize>) -> Result<Vec<AudioOrigin>, AudioIssue> {
        let mut base = 0;
        let mut result = Vec::new();
        for range in self.session.sample_ranges(self.frame) {
            let end = base + range.len() * 8;
            let lo = bits.start.max(base);
            let hi = bits.end.min(end);
            if lo < hi {
                let start = (range.start as u64) * 8;
                result.push(AudioOrigin {
                    frame_id: self.frame.id,
                    bits: start + (lo - base) as u64..start + (hi - base) as u64,
                });
            }
            base = end;
        }
        if bits.end > base || bits.start > bits.end {
            return Err(AudioIssue::InvalidUnit);
        }
        Ok(result)
    }
}

/// Compare the native presentation clock with the previous sample extent.
/// Millisecond clocks may alternate between the two adjacent integer values.
fn continuous(
    session: &AnalysisSession,
    previous: &MediaFrame,
    next: &MediaFrame,
    requirement: Continuity,
) -> bool {
    if previous.track_id != next.track_id
        || previous.codec != next.codec
        || session.sample_binding(previous) != session.sample_binding(next)
        || previous.is_corrupted
        || previous.is_error_propagated
    {
        return false;
    }
    let stamp = |frame: &MediaFrame| {
        session
            .frame_time(frame.id)
            .map_or((frame.pts_ms.saturating_mul(1000), 1000), |t| {
                let tick = session.timestamp_resolution_us(frame.id).unwrap_or(1);
                (t.micros(), tick)
            })
    };
    let (a, d1) = stamp(previous);
    let (b, d2) = stamp(next);
    b > a
        && (requirement == Continuity::CodedOrder
            || session.audio_duration_us(previous.id).is_none_or(|us| {
                b.abs_diff(a).abs_diff(us)
                    <= analyzer_playback::audio_clock_tolerance_us(d1.max(d2), us)
            }))
}

/// A reader can expose contextual syntax independently of PCM selection.
/// Validate the actual unit and backing before invoking a private decoder.
pub(super) fn inspect(
    session: &AnalysisSession,
    unit: &SubUnit,
    codec: CodecId,
    limit: usize,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
    read: impl FnOnce(
        &Access<'_>,
        Bytes,
        &mut dyn FnMut() -> bool,
    ) -> Result<(SyntaxTree, Option<analyzer_core::InspectMessage>), AudioIssue>,
) -> Result<InspectView, FrameError> {
    let run = || {
        check(cancelled)?;
        let frame = session
            .frame(unit.frame_id)
            .ok_or(AudioIssue::InvalidUnit)?;
        if session.sub_unit(unit.id) != Some(unit)
            || !frame.sub_units.contains(&unit.id)
            || unit.frame_id != frame.id
        {
            return Err(AudioIssue::InvalidUnit);
        }
        let access = Access::new(session, frame, codec)?;
        let bytes = if unit.byte_range == frame.payload_range {
            session.sample_bytes(frame, limit)?
        } else if unit.byte_range == frame.byte_range
            && session.queries().sample_fragments(frame.id).is_none()
            && unit.byte_range.len() <= limit
            && unit.byte_range.start <= frame.payload_range.start
            && frame.payload_range.end <= unit.byte_range.end
        {
            // An elementary access unit can include its transport header.
            // Keep the complete indexed record so the existing field spans
            // stay relative to the same input after expansion.
            session.source.slice_bytes(unit.byte_range.clone())?
        } else {
            return Err(AudioIssue::InvalidUnit);
        };
        let offset = match focus {
            Some(InspectFocus::Byte(byte)) => Some(byte),
            Some(InspectFocus::TableRow { table_start, .. }) => Some(table_start.byte as usize),
            _ => None,
        };
        if offset.is_some_and(|byte| byte >= bytes.len()) {
            return Err(AudioIssue::InvalidUnit);
        }
        let (tree, error) = read(&access, bytes.clone(), cancelled)?;
        check(cancelled)?;
        let backing = match session.queries().sample_fragments(frame.id) {
            Some(ranges) => ByteBacking::Reassembled {
                bytes: bytes.clone(),
                source_ranges: ranges.to_owned(),
            },
            None => ByteBacking::StreamSlice {
                layer_range: unit.byte_range.clone(),
                outer_range: frame.byte_range.clone(),
            },
        };
        Ok(InspectView::new(
            session,
            unit.inspect_target,
            &unit.label,
            backing,
            bytes,
            tree,
            error,
        ))
    };
    run().map_err(|issue| issue.inspection(unit.frame_id))
}

#[cfg(test)]
pub(super) fn expanded_unit(session: &AnalysisSession, id: analyzer_core::FrameId) -> InspectView {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    let unit_id = session.frame(id).unwrap().sub_units[0];
    let unit = session.sub_unit(unit_id).unwrap();
    let inspect = crate::playback().unit_inspector(session, unit_id).unwrap();
    assert!(inspect(session, unit, None, &mut || true).is_err());
    let stack = session.resolve_lineage(EntityAnchor::SubUnit(unit_id));
    let initial = inspect_lineage_node(session, stack.active_node().unwrap()).unwrap();
    let region = initial.region_for_unit(session, unit_id).unwrap();
    let page = inspect(session, unit, None, &mut || false).unwrap();
    let view = initial.with_unit_page(session, region, page).unwrap();
    assert_eq!(initial.raw_bytes, view.raw_bytes);
    assert!(!initial.unit_loaded(unit_id));
    assert!(view.unit_loaded(unit_id));
    assert!(
        view.unit_error(unit_id).is_none(),
        "{:?}",
        view.unit_error(unit_id)
    );
    assert!(!view.tree.output_budget_exhausted);
    view
}
