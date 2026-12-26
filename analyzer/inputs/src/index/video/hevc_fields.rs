//! HEVC fields are independent pictures, including in the DPB. Association
//! is a display decision in output order (H.265 (07/2024) D.3.3, Table D.2).
use std::collections::BTreeMap;

use analyzer_core::{
    DisplayStructure, FieldAssociation, FieldParity, FrameId, FrameKind, PictureReferences,
    RecordContext, RecordOutput, TimingIndication, TrackId,
    presentation::{ConfigurationId, Pairing, PresentationIndex},
};
use imbl::HashMap;

use super::{Lists, references};

// H.265 A.4.2 bounds MaxDpbSize by 16. Do not let missing partners turn
// the reorder window into a second, unbounded history of the track.
const MAX_PENDING_FIELDS: usize = 16;

#[derive(Debug, Default, Clone)]
pub(super) struct FieldOrder(HashMap<TrackId, Window>);

#[derive(Debug, Default, Clone)]
struct Window {
    origin: Option<(i64, FieldParity)>,
    pending: BTreeMap<i64, Field>,
}

#[derive(Debug, Copy, Clone)]
struct Field {
    id: FrameId,
    parity: FieldParity,
    association: FieldAssociation,
    output: RecordOutput,
    duplicate: bool,
    configuration: Option<ConfigurationId>,
    generation: Option<u64>,
    description: Option<u32>,
    epoch: Option<u64>,
}

impl Field {
    fn read(
        record: RecordContext<'_>,
        picture: &PictureReferences,
        graph: &PresentationIndex,
    ) -> Option<Self> {
        let frame = record.frame;
        if record.projected.is_some()
            || record.output == RecordOutput::Suppressed
            || frame.is_corrupted
            || frame.is_error_propagated
            || !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            || record.description.is_some_and(|d| !d.supported)
            || graph.has_display(frame.id) == Some(false)
        {
            return None;
        }
        let timing = picture.timing()?;
        let DisplayStructure::Field {
            parity,
            association,
        } = timing.structure()?
        else {
            return None;
        };
        let TimingIndication::Signalled(signal) = &timing.indication else {
            return None;
        };
        Some(Self {
            id: frame.id,
            parity,
            association,
            output: record.output,
            duplicate: signal.duplicate,
            configuration: graph
                .sample_for_record(frame.id)
                .and_then(|s| s.configuration),
            generation: record.description.map(|d| d.generation),
            description: record.description.map(|d| d.index),
            epoch: record.epoch,
        })
    }

    fn association_with(self, second: Self) -> Option<Pairing> {
        if self.parity == second.parity
            || self.epoch != second.epoch
            || self.configuration != second.configuration
            || self.generation != second.generation
            || self.description != second.description
            || self.association == FieldAssociation::Previous
            || second.association == FieldAssociation::Next
        {
            return None;
        }
        let explicit = self.association == FieldAssociation::Next
            || second.association == FieldAssociation::Previous;
        // Without a hint, a duplicated field denotes a repeat of the
        // previous field of the same parity (D.3.3 note 6).
        if !explicit && (self.duplicate || second.duplicate) {
            return None;
        }
        match (self.output, second.output) {
            (
                RecordOutput::Timed { start, duration_us },
                RecordOutput::Timed { start: next, .. },
            ) if start.domain == next.domain => {
                let delta = next
                    .checked_micros()?
                    .checked_sub(start.checked_micros()?)?;
                // Absolute timestamps and durations can round in opposing
                // directions at a fractional microsecond boundary.
                if delta <= 0
                    || match duration_us {
                        Some(us) => us == 0 || us.abs_diff(delta as u64) > 1,
                        None => !explicit,
                    }
                {
                    return None;
                }
            }
            (RecordOutput::Unclocked, RecordOutput::Unclocked) if explicit => {}
            _ => return None,
        }
        Some(if explicit {
            Pairing::Signalled
        } else {
            Pairing::Consecutive
        })
    }
}

impl Window {
    fn companion(&self, poc: i64, field: Field) -> Option<i64> {
        match field.association {
            FieldAssociation::Previous => return poc.checked_sub(1),
            FieldAssociation::Next => return poc.checked_add(1),
            FieldAssociation::Unspecified => {}
        }
        // An adjacent explicit association takes precedence over inferred
        // cadence. Never slide the origin forward to compensate for a hole.
        let previous = poc.checked_sub(1)?;
        let next = poc.checked_add(1)?;
        let left = self
            .pending
            .get(&previous)
            .is_some_and(|p| p.association == FieldAssociation::Next);
        let right = self
            .pending
            .get(&next)
            .is_some_and(|p| p.association == FieldAssociation::Previous);
        if left || right {
            return match (left, right) {
                (true, false) => Some(previous),
                (false, true) => Some(next),
                _ => None,
            };
        }
        let (start, parity) = self.origin?;
        let offset = poc.checked_sub(start)?;
        if offset < 0 || (offset % 2 == 0) != (parity == field.parity) {
            return None;
        }
        Some(if offset % 2 == 0 { next } else { previous })
    }

    fn insert(&mut self, poc: i64, field: Field) -> Option<(Field, Field, Pairing)> {
        if let Some(other_poc) = self.companion(poc, field)
            && let Some(&other) = self.pending.get(&other_poc)
        {
            let (first, second) = if poc < other_poc {
                (field, other)
            } else {
                (other, field)
            };
            let basis = first.association_with(second)?;
            self.pending.remove(&other_poc);
            return Some((first, second, basis));
        }
        self.pending.insert(poc, field);
        if self.pending.len() > MAX_PENDING_FIELDS {
            self.pending.pop_first();
        }
        None
    }
}

impl FieldOrder {
    pub(super) fn observe(
        &mut self,
        record: RecordContext<'_>,
        lists: &Lists,
        graph: &mut PresentationIndex,
    ) {
        let frame = record.frame;
        let track = frame.track_id;
        let Some(picture) = lists.references.picture(frame.id) else {
            self.0.remove(&track);
            return;
        };
        let Some(field) = Field::read(record, picture, graph) else {
            self.0.remove(&track);
            return;
        };
        let window = self.0.entry(track).or_default();
        if picture.dpb.marking.is_random_access_reset() {
            window.pending.clear();
            window.origin = (field.association != FieldAssociation::Previous && !field.duplicate)
                .then_some((picture.poc, field.parity));
        }
        let Some((first, second, basis)) = window.insert(picture.poc, field) else {
            return;
        };
        // Resolve the original chains at both slices. An in-band replacement
        // can reuse every parameter-set ID and the same sample description.
        let selected = |id| {
            let source = lists.references.picture(id)?;
            references::selected_hevc(source, |unit| {
                let nal = record.units.get(unit.0 as usize)?;
                Some(
                    lists
                        .parameters
                        .get(&track)?
                        .at_unit(nal)
                        .hevc(),
                )
            })
        };
        if let (Some(a), Some(b)) = (selected(first.id), selected(second.id))
            && a.sps == b.sps
            && a.pps == b.pps
            && a.vps == b.vps
        {
            graph.pair_fields(first.id, second.id, first.parity, basis);
        }
    }
}
