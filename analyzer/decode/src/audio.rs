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
use wire_codec::{
    DEFAULT_MAX_WIRE_FRAME_LEN, DEFAULT_TABLE_INLINE_LIMIT, InspectFocus, InspectOptions,
    SyntaxTree, WireInspectWith,
};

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
    pub fn in_coded_order(&self) -> Self {
        Self {
            continuity: Continuity::CodedOrder,
            ..*self
        }
    }

    pub fn bytes(&self) -> Result<Bytes, AudioIssue> {
        // Includes the largest single sync frame and every supported padded Layer III frame.
        self.bounded_bytes(4096)
    }

    pub fn bounded_bytes(&self, limit: usize) -> Result<Bytes, AudioIssue> {
        self.check_integrity()?;
        self.sample_bytes(limit)
    }

    /// An independent packet's syntax can still explain a failed index
    /// check. Preserve that typed cause, but never pass a damaged packet
    /// to reconstruction, even if the local syntax alone looks valid.
    pub fn parse_packet<T>(
        &self,
        limit: usize,
        parse: impl FnOnce(Bytes) -> Result<T, AudioIssue>,
    ) -> Result<T, AudioIssue> {
        let parsed = parse(self.sample_bytes(limit)?);
        // Unsupported syntax alone cannot explain external damage. A
        // concrete syntax fault, however, carries a more precise cause.
        match parsed {
            Err(issue) if !issue.unsupported_configuration() => Err(issue),
            result => {
                self.check_integrity()?;
                result
            }
        }
    }

    fn check_integrity(&self) -> Result<(), AudioIssue> {
        if self.frame.is_corrupted || self.frame.is_error_propagated {
            return Err(AudioIssue::Damaged);
        }
        Ok(())
    }

    fn sample_bytes(&self, limit: usize) -> Result<Bytes, AudioIssue> {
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

    /// Is this the first sample of an indexed run? At the replay limit we
    /// can consult binding identities but cannot open another track record.
    pub fn starts_binding(&self) -> bool {
        let Some(index) = self.position.index.checked_sub(1) else {
            return true;
        };
        let previous = self.session.track_frames(self.position.track)[index];
        self.position.binding.configuration == Some(previous)
            || self
                .session
                .queries()
                .container()
                .and_then(|reader| reader.sample_binding(previous))
                .is_some_and(|binding| binding != self.position.binding)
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
        let ranges = self.session.sample_ranges(self.frame);
        if ranges
            .iter()
            .any(|r| r.start > r.end || r.end as u64 > u64::MAX / 8)
        {
            return Err(AudioIssue::InvalidUnit);
        }
        let parts = ranges.iter().map(|range| AudioOrigin {
            frame_id: self.frame.id,
            bits: range.start as u64 * 8..range.end as u64 * 8,
        });
        AudioOrigin::project(parts, bits.start as u64..bits.end as u64)
            .ok_or(AudioIssue::InvalidUnit)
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
        if matches!(focus, Some(InspectFocus::Byte(offset)) if offset >= bytes.len()) {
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

pub(super) fn table_options(focus: Option<&InspectFocus>) -> Result<InspectOptions, AudioIssue> {
    let options = InspectOptions::new();
    match focus {
        Some(InspectFocus::Group { .. }) => Err(AudioIssue::InvalidUnit),
        Some(target) => Ok(options.with_table_page(target, DEFAULT_TABLE_INLINE_LIMIT)),
        None => Ok(options),
    }
}

/// Standalone lossless packets can be inspected even if the enclosing
/// sample's clock is invalid. Page the same syntax used at ingestion.
pub(super) fn inspect_lossless<T, Ctx>(
    session: &AnalysisSession,
    unit: &SubUnit,
    codec: CodecId,
    kind: analyzer_core::SubUnitKind,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
    context: impl FnOnce() -> Result<Ctx, AudioIssue>,
) -> Result<InspectView, FrameError>
where
    T: WireInspectWith<Ctx, Error: From<wire_codec::WireCodecError>>,
    AudioIssue: From<T::Error>,
{
    inspect(
        session,
        unit,
        codec,
        DEFAULT_MAX_WIRE_FRAME_LEN,
        focus.clone(),
        cancelled,
        |_, bytes, _| {
            if unit.kind != kind {
                return Err(AudioIssue::InvalidUnit);
            }
            let options = table_options(focus.as_ref())?;
            let report = T::inspect_bytes_with_options(bytes, context()?, options);
            Ok((
                report.tree,
                report
                    .parsed
                    .err()
                    .map(|err| AudioIssue::from(err).inspection_message()),
            ))
        },
    )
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
