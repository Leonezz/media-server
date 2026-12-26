//! HEVC fields are independent pictures, including in the DPB. Association
//! is a display decision in output order (H.265 (07/2024) D.3.3, Table D.2).
use std::collections::BTreeMap;

use analyzer_core::{
    DisplayStructure, FieldAssociation, FieldParity, FrameId, FrameKind, PictureReferences,
    RecordContext, RecordOutput, TimingIndication, TrackId,
    presentation::{FieldMismatch, Pairing, PresentationIndex},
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
    generation: Option<u64>,
}

impl Field {
    fn read(
        record: RecordContext<'_>,
        picture: &PictureReferences,
        graph: &PresentationIndex,
    ) -> Option<Self> {
        let frame = record.frame;
        if !record.sample
            || record.projected.is_some_and(|p| p.is_err())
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
            generation: record.description.map(|d| d.generation),
        })
    }

    fn association_with(self, second: Self) -> Result<Pairing, FieldMismatch> {
        if self.parity == second.parity {
            return Err(FieldMismatch::Parity);
        }
        if self.generation != second.generation {
            return Err(FieldMismatch::Configuration);
        }
        let explicit = self.association == FieldAssociation::Next
            || second.association == FieldAssociation::Previous;
        // Without a hint, a duplicated field denotes a repeat of the
        // previous field of the same parity (D.3.3 note 6).
        if (self.duplicate && self.association == FieldAssociation::Unspecified)
            || (second.duplicate && second.association == FieldAssociation::Unspecified)
        {
            return Err(FieldMismatch::Duplicate);
        }
        match (self.output, second.output) {
            (
                RecordOutput::Timed { start, duration_us },
                RecordOutput::Timed { start: next, .. },
            ) if start.domain == next.domain => {
                let delta = next
                    .checked_micros()
                    .zip(start.checked_micros())
                    .and_then(|(end, begin)| end.checked_sub(begin))
                    .and_then(|us| u64::try_from(us).ok())
                    .filter(|&us| us > 0)
                    .ok_or(FieldMismatch::Timing)?;
                // Absolute timestamps and durations can round in opposing
                // directions at a fractional microsecond boundary.
                if match duration_us {
                    Some(us) => us == 0 || us.abs_diff(delta) > 1,
                    None => !explicit,
                } {
                    return Err(FieldMismatch::Timing);
                }
            }
            (RecordOutput::Unclocked, RecordOutput::Unclocked) if explicit => {}
            _ => return Err(FieldMismatch::Timing),
        }
        Ok(if explicit {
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
        // An unspecified field needs a stable cadence. Requiring both
        // directions to agree prevents the first decoded neighbour from
        // stealing a field whose other neighbour has not yet arrived.
        let previous = poc.checked_sub(1)?;
        let next = poc.checked_add(1)?;
        let (start, parity) = self.origin?;
        let offset = poc.checked_sub(start)?;
        if offset < 0 || (offset % 2 == 0) != (parity == field.parity) {
            return None;
        }
        Some(if offset % 2 == 0 { next } else { previous })
    }

    fn insert(&mut self, poc: i64, field: Field) -> Option<(Field, Field)> {
        if let Some(other_poc) = self.companion(poc, field)
            && let Some(&other) = self.pending.get(&other_poc)
            && self.companion(other_poc, other) == Some(poc)
        {
            let (first, second) = if poc < other_poc {
                (field, other)
            } else {
                (other, field)
            };
            self.pending.remove(&other_poc);
            return Some((first, second));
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
        let reset = picture.dpb.marking.is_random_access_reset();
        if reset || !picture.timing().is_some_and(|timing| timing.field_sequence) {
            self.0.remove(&track);
        }
        let Some(field) = Field::read(record, picture, graph) else {
            // A hole at a known POC cannot move the cadence or erase a
            // different, reordered pair. A new sequence did reset it above.
            return;
        };
        let window = self.0.entry(track).or_default();
        if reset && field.association != FieldAssociation::Previous && !field.duplicate {
            window.origin = Some((picture.poc, field.parity));
        }
        let Some((first, second)) = window.insert(picture.poc, field) else {
            return;
        };
        // Resolve the original chains at both slices. An in-band replacement
        // can reuse every parameter-set ID and the same sample description.
        let selected = |id| {
            let source = lists.references.picture(id)?;
            references::selected_hevc(source, |unit| {
                let nal = record.units.get(unit.0 as usize)?;
                Some(lists.parameters.get(&track)?.at_unit(nal).hevc())
            })
        };
        let basis = match (selected(first.id), selected(second.id)) {
            (Some(a), Some(b)) if a.sps == b.sps && a.pps == b.pps && a.vps == b.vps => {
                first.association_with(second)
            }
            _ => Err(FieldMismatch::Configuration),
        };
        graph.resolve_fields(first.id, second.id, first.parity, basis);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisSession, Inputs, SampleDescription, TrackAnalyzers};

    const BASE: &[u8] = include_bytes!("../../../../decode/tests/field-tff.mp4");

    fn session() -> AnalysisSession {
        Inputs::from_bytes("fields.mp4", BASE.into(), None).unwrap()
    }

    fn change(s: &AnalysisSession, edits: &[(u32, u8)]) -> AnalysisSession {
        let mut bytes = BASE.to_vec();
        for &(id, value) in edits {
            let t = s.picture_references(FrameId(id)).unwrap().timing().unwrap();
            let TimingIndication::Signalled(signal) = &t.indication else {
                panic!()
            };
            let unit = s.sub_unit(signal.unit).unwrap();
            let start = unit.byte_range.start + signal.span.byte_range().start;
            assert!(matches!(bytes[start], 0x11 | 0x21));
            bytes[start] = value;
        }
        Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap()
    }

    #[test]
    fn hevc_missing_repeated_or_contradictory_fields_never_shift_later_pairs() {
        let s = session();
        // Record 3 is POC 2. Its lower neighbour (POC 1) arrives last.
        for value in [0x13, 0xd1, 0x21, 0x91] {
            let changed = change(&s, &[(3, value)]);
            let graph = changed.presentation();
            for id in [2, 3] {
                assert_eq!(graph.field_pair(FrameId(id)), None);
                assert_ne!(graph.has_display(FrameId(id)), Some(false));
            }
            if value == 0x13 {
                assert_eq!(
                    graph.field_mismatch(FrameId(2)),
                    Some(FieldMismatch::Duplicate)
                );
            }
            for (first, second) in [(1, 4), (7, 6), (5, 10), (9, 8), (12, 11)] {
                let pair = graph.field_pair(FrameId(first)).unwrap();
                assert_eq!(pair.second(), FrameId(second));
                assert_eq!(pair.basis(), Pairing::Consecutive);
            }
        }
        // With no initial parity, timing by itself cannot establish phase.
        let missing = change(&s, &[(1, 0xd1)]);
        assert!((1..=12).all(|id| missing.presentation().field_pair(FrameId(id)).is_none()));
        // D.3.3 note 6 allows a duplicate with its own pairing indication.
        let indicated = change(&s, &[(1, 0xd1), (3, 0xb3), (2, 0xa1)]);
        let pair = indicated.presentation().field_pair(FrameId(2)).unwrap();
        assert_eq!(pair.first(), FrameId(3));
        assert_eq!(pair.basis(), Pairing::Signalled);
        assert_eq!(pair.source(5), (FrameId(2), 2));
        assert_eq!(pair.source(4), (FrameId(3), 2));
    }

    fn observe<'a>(
        s: &'a AnalysisSession,
        index: &mut TrackAnalyzers,
        graph: &mut PresentationIndex,
        id: u32,
        edit: impl FnOnce(&mut RecordContext<'a>),
    ) {
        let frame = s.frame(FrameId(id)).unwrap();
        let mut record = RecordContext {
            format: s.format,
            source: &s.source,
            frame,
            units: &s.sub_units,
            projected: None,
            sample: id != 0,
            epoch: Some(1),
            output: RecordOutput::Timed {
                start: s.frame_time(frame.id).unwrap(),
                duration_us: Some(41_667),
            },
            description: Some(SampleDescription {
                index: 1,
                generation: 1,
                supported: true,
                has_configuration: true,
                in_band: false,
            }),
        };
        edit(&mut record);
        index.observe(record, graph).unwrap();
    }

    #[test]
    fn hevc_reordered_partners_respect_sample_boundaries_and_snapshot_identity() {
        use FieldMismatch::*;
        let s = session();
        let mut before = PresentationIndex::default();
        let mut initial = crate::index::analyzers();
        for id in 0..=2 {
            observe(&s, &mut initial, &mut before, id, |_| {});
        }
        let (first, second) = (FrameId(3), FrameId(2));
        for (case, reason) in [
            ("same", None),
            ("epoch", Some(Discontinuity)),
            ("description", Some(Configuration)),
            ("generation", Some(Configuration)),
            ("gap", Some(Timing)),
            ("missing", Some(Timing)),
            ("suppressed", None),
        ] {
            let mut graph = before.clone();
            let mut index = initial.clone();
            observe(&s, &mut index, &mut graph, 3, |record| match case {
                "epoch" => record.epoch = Some(2),
                "description" => record.description.as_mut().unwrap().index = 2,
                "generation" => record.description.as_mut().unwrap().generation = 2,
                "gap" => {
                    let RecordOutput::Timed { duration_us, .. } = &mut record.output else {
                        panic!()
                    };
                    *duration_us = Some(20_000);
                }
                "missing" => record.output = RecordOutput::Unclocked,
                "suppressed" => record.output = RecordOutput::Suppressed,
                "same" => {}
                _ => unreachable!(),
            });
            for id in [first, second] {
                assert_eq!(graph.field_mismatch(id), reason, "{case}");
                assert_eq!(graph.field_pair(id).is_some(), case == "same", "{case}");
            }
            assert_eq!(
                initial.prefix_unchanged(&before, &graph),
                case == "suppressed"
            );
            assert_eq!(graph.has_display(second) == Some(false), case == "same");
            assert_eq!(before.has_display(second), None);
            assert!(before.field_pair(second).is_none());
        }
    }

    #[test]
    fn hevc_field_window_is_bounded_and_never_guesses_a_clock() {
        let mut window = Window::default();
        let field = Field {
            id: FrameId(1),
            parity: FieldParity::Top,
            association: FieldAssociation::Next,
            output: RecordOutput::Unclocked,
            duplicate: false,
            generation: None,
        };
        for poc in (0..256).step_by(2) {
            assert!(window.insert(poc, field).is_none());
            assert!(window.pending.len() <= MAX_PENDING_FIELDS);
        }
        let other = Field {
            id: FrameId(2),
            parity: FieldParity::Bottom,
            association: FieldAssociation::Previous,
            ..field
        };
        assert!(window.insert(1, other).is_none());
        let (a, b) = window.insert(255, other).unwrap();
        assert_eq!(a.association_with(b), Ok(Pairing::Signalled));
        let unmarked = |f: Field| Field {
            association: FieldAssociation::Unspecified,
            ..f
        };
        assert_eq!(
            unmarked(a).association_with(unmarked(b)),
            Err(FieldMismatch::Timing)
        );
        assert_eq!(window.companion(i64::MAX, field), None);
        assert_eq!(window.companion(i64::MIN, other), None);
    }
}
