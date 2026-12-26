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
        (id == self.second).then(|| match self.first_parity {
            FieldParity::Top => SampleRows::BottomField,
            FieldParity::Bottom => SampleRows::TopField,
        })
    }
}

impl PresentationIndex {
    pub fn field_pair(&self, record: FrameId) -> Option<FieldPair> {
        self.field_pairs
            .get(*self.pair_by_source.get(&record)?)
            .copied()
    }

    /// A codec supplies order and supporting evidence. Commit both reverse
    /// links and the display decision together, never rewriting a source.
    pub fn pair_fields(
        &mut self,
        first: FrameId,
        second: FrameId,
        first_parity: FieldParity,
        basis: Pairing,
    ) -> Option<FieldPair> {
        if first == second
            || [first, second].into_iter().any(|id| {
                self.records.get(id.0 as usize).is_none()
                    || self.has_display(id).is_some()
                    || self.pair_by_source.contains_key(&id)
            })
        {
            return None;
        }
        let pair = FieldPair {
            first,
            second,
            first_parity,
            basis,
        };
        let index = self.field_pairs.len();
        self.field_pairs.push(pair);
        self.pair_by_source.insert(first, index);
        self.pair_by_source.insert(second, index);
        self.records[first.0 as usize].has_display = Some(true);
        self.suppress_output(second);
        Some(pair)
    }

    pub(crate) fn field_prefix_unchanged(&self, after: &Self) -> bool {
        after
            .field_pairs
            .range(self.field_pairs.len()..)
            .all(|pair| {
                [pair.first, pair.second]
                    .into_iter()
                    .all(|id| id.0 as usize >= self.records.len())
            })
    }
}
