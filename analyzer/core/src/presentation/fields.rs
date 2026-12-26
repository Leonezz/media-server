//! A display may weave two independently reconstructed field pictures.
//! Both remain addressable from the original clock, reference and byte maps.
use super::PresentationIndex;
use crate::{FieldParity, FrameId, model::SampleRows};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pairing {
    /// An explicit association names the adjacent complementary field.
    Signalled,
    /// Consecutive output positions on a continuous, timed field sequence.
    Consecutive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldPair {
    first: FrameId,
    second: FrameId,
    first_parity: FieldParity,
    basis: Pairing,
}

impl FieldPair {
    /// The first field in presentation order owns the display occurrence.
    pub fn first(self) -> FrameId {
        self.first
    }
    pub fn second(self) -> FrameId {
        self.second
    }
    pub fn first_parity(self) -> FieldParity {
        self.first_parity
    }
    pub fn basis(self) -> Pairing {
        self.basis
    }

    /// Source picture and local row in the selected component's own grid.
    pub fn source(self, row: u32) -> (FrameId, u32) {
        let grid = self.first_parity.rows();
        let local = grid.grid_row(row);
        let source = if grid.display_row(local) == Some(row) {
            self.first
        } else {
            self.second
        };
        (source, local)
    }

    pub fn rows(self, id: FrameId) -> Option<SampleRows> {
        if id == self.first {
            return Some(self.first_parity.rows());
        }
        (id == self.second).then_some(match self.first_parity {
            FieldParity::Top => SampleRows::BottomField,
            FieldParity::Bottom => SampleRows::TopField,
        })
    }
}

/// An identified neighbour could not participate in the same display.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldMismatch {
    Discontinuity,
    Configuration,
    Timing,
    Parity,
    Duplicate,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum FieldDecision {
    Weave(FieldPair),
    Separate([FrameId; 2], FieldMismatch),
}

impl FieldDecision {
    fn sources(self) -> [FrameId; 2] {
        match self {
            Self::Weave(pair) => [pair.first, pair.second],
            Self::Separate(sources, _) => sources,
        }
    }
}

impl PresentationIndex {
    fn field_decision(&self, record: FrameId) -> Option<FieldDecision> {
        self.field_decisions
            .get(*self.field_by_source.get(&record)?)
            .copied()
    }

    pub fn field_pair(&self, record: FrameId) -> Option<FieldPair> {
        match self.field_decision(record)? {
            FieldDecision::Weave(pair) => Some(pair),
            FieldDecision::Separate(..) => None,
        }
    }

    pub fn field_mismatch(&self, record: FrameId) -> Option<FieldMismatch> {
        match self.field_decision(record)? {
            FieldDecision::Weave(_) => None,
            FieldDecision::Separate(_, reason) => Some(reason),
        }
    }

    /// The analyzer resolves neighbours while observing the later coded
    /// sample. Commit the decision and both reverse links together.
    pub fn resolve_fields(
        &mut self,
        first: FrameId,
        second: FrameId,
        first_parity: FieldParity,
        basis: Result<Pairing, FieldMismatch>,
    ) {
        let (Some(a), Some(b)) = (
            self.sample_for_record(first),
            self.sample_for_record(second),
        ) else {
            return;
        };
        if first == second
            || a.track != b.track
            || Some(first.max(second).0 as usize) != self.records.len().checked_sub(1)
            || [first, second]
                .into_iter()
                .any(|id| self.has_display(id).is_some() || self.field_by_source.contains_key(&id))
        {
            return;
        }
        let basis = if a.epoch != b.epoch {
            Err(FieldMismatch::Discontinuity)
        } else if a.description != b.description || a.configuration != b.configuration {
            Err(FieldMismatch::Configuration)
        } else {
            basis
        };
        let decision = match basis {
            Ok(basis) => {
                self.records[first.0 as usize].has_display = Some(true);
                self.suppress_output(second);
                FieldDecision::Weave(FieldPair {
                    first,
                    second,
                    first_parity,
                    basis,
                })
            }
            Err(reason) => FieldDecision::Separate([first, second], reason),
        };
        let index = self.field_decisions.len();
        self.field_decisions.push(decision);
        for id in [first, second] {
            self.field_by_source.insert(id, index);
        }
    }

    pub(crate) fn field_prefix_unchanged(&self, after: &Self) -> bool {
        after
            .field_decisions
            .range(self.field_decisions.len()..)
            .all(|decision| {
                decision
                    .sources()
                    .into_iter()
                    .all(|id| id.0 as usize >= self.records.len())
            })
    }
}
