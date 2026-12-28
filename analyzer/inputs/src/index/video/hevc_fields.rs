//! HEVC fields are independent pictures, including in the DPB. Association
//! is a display decision in output order (H.265 (07/2024) D.3.3, Table D.2).
use std::collections::BTreeMap;

use analyzer_core::{
    DisplayStructure, FieldAssociation, FieldParity, FrameId, FrameKind, PictureReferences,
    RecordContext, RecordOutput, TimingIndication, TrackId,
    presentation::{FieldMismatch, FieldPair, Pairing, PresentationIndex},
};
use imbl::HashMap;

use super::{Lists, references};

// H.265 A.4.2 bounds MaxDpbSize by 16. Do not let missing partners turn
// the reorder window into a second, unbounded history of the track.
const MAX_PENDING_FIELDS: usize = 16;

// Capture-wide bound, including other tracks. A missing partner on a
// dormant video track must not hold live diagnostics indefinitely.
const MAX_FIELD_RECORD_SPAN: usize = 512;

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
        // Only source corruption constrains pairing. The doctor computes
        // propagated damage from this index and may have run on an older snapshot.
        if (!record.sample && !record.format.uses_start_codes())
            || record.projected.is_some_and(|p| p.is_err())
            || record.output == RecordOutput::Suppressed
            || frame.is_corrupted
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
                if match duration_us {
                    Some(us) => !FieldPair::adjacent_starts(delta, us),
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
        // Output RADLs can precede the IRAP in POC order. The reset
        // already cut off the previous sequence, so use signed phase.
        let first = offset.rem_euclid(2) == 0;
        if first != (parity == field.parity) {
            return None;
        }
        Some(if first { next } else { previous })
    }

    fn insert(&mut self, poc: i64, field: Field) -> Option<(Field, Field)> {
        self.pending.retain(|_, other| {
            (field.id.0.saturating_sub(other.id.0) as usize) < MAX_FIELD_RECORD_SPAN
        });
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
    pub(super) fn pending_start(&self, graph: &PresentationIndex) -> Option<usize> {
        // Only a second field arriving before its first can become hidden.
        // Once the span expires a future insertion cannot claim it.
        self.0
            .values()
            .flat_map(|window| {
                window.pending.iter().filter_map(|(&poc, &field)| {
                    let start = field.id.0 as usize;
                    (window.companion(poc, field)? < poc
                        && graph.record_count().saturating_sub(start) < MAX_FIELD_RECORD_SPAN)
                        .then_some(start)
                })
            })
            .min()
    }

    pub(super) fn observe(
        &mut self,
        record: RecordContext<'_>,
        lists: &Lists,
        graph: &mut PresentationIndex,
    ) {
        let frame = record.frame;
        let track = frame.track_id;
        if let Some(picture) = lists.references.picture(frame.id) {
            self.observe_picture(record, picture, lists, graph);
        }
        // A VCL carrying EOS may still close a pair. Only the reference
        // tracker decides whether metadata or a new header ended the sequence.
        if !lists.references.tracking(track) {
            self.0.remove(&track);
        }
    }

    fn observe_picture(
        &mut self,
        record: RecordContext<'_>,
        picture: &PictureReferences,
        lists: &Lists,
        graph: &mut PresentationIndex,
    ) {
        let track = record.frame.track_id;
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
                Some(lists.parameters.get(track)?.at_unit(nal).hevc())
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
                inspection_only: false,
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
    fn hevc_explicit_annex_b_pairs_survive_repeated_parameters_but_not_eos() {
        use crate::formats::HEVC_ANNEX_B;
        // Decode order 0,3,2. The bottom field arrives before the top one.
        // No sample descriptions, no synthetic PTS and no inferred cadence.
        for (explicit, eos) in [(true, false), (false, false), (true, true)] {
            let mut data = Vec::new();
            let mut nal = |bytes: &[u8]| {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(bytes);
            };
            for range in [
                7709..7733,
                7738..7779,
                7784..7791,
                48..54,
                58..1313,
                1317..1335,
            ] {
                nal(&BASE[range]);
            }
            let timing = |value| [0x4e, 1, 1, 1, value, 0x80];
            nal(&timing(if explicit { 0xa1 } else { 0x21 }));
            nal(&BASE[1356..2334]);
            nal(&BASE[2338..2356]);
            if eos {
                nal(&[0x48, 1]);
            }
            nal(&BASE[7784..7791]);
            nal(&timing(if explicit { 0xb1 } else { 0x11 }));
            nal(&BASE[2377..2659]);
            nal(&BASE[2663..2681]);
            let session = Inputs::from_source(
                crate::ByteSource::from_bytes("raw.h265", data.into()),
                HEVC_ANNEX_B,
            )
            .unwrap();
            let ids: Vec<_> = session
                .frames
                .iter()
                .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
                .map(|f| f.id)
                .collect();
            assert_eq!(ids.len(), 3);
            let graph = session.presentation();
            assert!(graph.samples().is_empty());
            let pair = graph.field_pair(ids[1]);
            assert_eq!(
                pair.is_some(),
                explicit && !eos,
                "{explicit} {eos}: {:?}",
                graph.field_mismatch(ids[1])
            );
            if let Some(pair) = pair {
                assert_eq!(
                    (pair.first(), pair.second(), pair.basis()),
                    (ids[2], ids[1], Pairing::Signalled)
                );
            }
        }
    }

    #[test]
    fn hevc_radl_phase_is_signed_and_expired_records_cannot_pair() {
        let field = |id, parity| Field {
            id: FrameId(id),
            parity,
            association: FieldAssociation::Unspecified,
            output: RecordOutput::Unclocked,
            duplicate: false,
            generation: None,
        };
        let mut window = Window {
            origin: Some((0, FieldParity::Top)),
            ..Window::default()
        };
        assert!(window.insert(-1, field(1, FieldParity::Bottom)).is_none());
        let (first, second) = window.insert(-2, field(2, FieldParity::Top)).unwrap();
        assert_eq!((first.id, second.id), (FrameId(2), FrameId(1)));
        assert!(window.insert(3, field(3, FieldParity::Bottom)).is_none());
        assert!(
            window
                .insert(2, field(3 + MAX_FIELD_RECORD_SPAN as u32, FieldParity::Top))
                .is_none()
        );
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
