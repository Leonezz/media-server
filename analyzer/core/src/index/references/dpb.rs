//! Reference state from the codec trackers. One snapshot is shared by the
//! picture that produced it and the next picture on the same track.

use std::{fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefMarking {
    None,
    Idr { long_term: bool },
    Sliding,
    Adaptive(Vec<Mmco>),
}

/// Memory management control operations. Omit the terminating operation 0.
/// Short-term differences include the implicit +1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmco {
    ForgetShort(u64),
    ForgetLong(u64),
    AssignLong { difference: u64, index: u64 },
    SetMaxLongPlusOne(u64),
    Reset,
    MarkLong(u64),
}

use crate::{FrameId, model::SampleRows};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpbSlot {
    /// Numbered slots include a reset of FrameNum after MMCO 5.
    NumberedShort(u16, SampleRows),
    NumberedLong(u8, SampleRows),
    ShortTerm,
    LongTerm,
}

impl fmt::Display for DpbSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rows = match self {
            Self::NumberedShort(n, rows) => {
                write!(f, "ST {n}")?;
                rows
            }
            Self::NumberedLong(n, rows) => {
                write!(f, "LT {n}")?;
                rows
            }
            Self::ShortTerm => return f.write_str("ST"),
            Self::LongTerm => return f.write_str("LT"),
        };
        match rows {
            SampleRows::Frame => Ok(()),
            SampleRows::TopField => f.write_str(" top"),
            SampleRows::BottomField => f.write_str(" bottom"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpbEntry {
    pub frame: FrameId,
    pub slot: DpbSlot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DpbMarking {
    MemoryManagement(RefMarking),
    /// Two complete sets of field operations in decoding order.
    TopFirst([RefMarking; 2]),
    BottomFirst([RefMarking; 2]),
    RandomAccessReset,
    ReferenceSet,
    SkippedRasl,
}

impl DpbMarking {
    fn initial_marking(&self) -> Option<&RefMarking> {
        match self {
            Self::MemoryManagement(marking) => Some(marking),
            Self::TopFirst(pair) | Self::BottomFirst(pair) => Some(&pair[0]),
            Self::RandomAccessReset | Self::ReferenceSet | Self::SkippedRasl => None,
        }
    }

    /// Starts a new independently decodable sequence. An in-stream CRA
    /// retains the preceding pictures for its leading RASLs.
    pub fn is_random_access_reset(&self) -> bool {
        matches!(self, Self::RandomAccessReset)
            || matches!(self.initial_marking(), Some(RefMarking::Idr { .. }))
    }

    pub fn resets_poc(&self) -> bool {
        self.is_random_access_reset()
            || matches!(self.initial_marking(), Some(RefMarking::Adaptive(ops)) if ops.contains(&Mmco::Reset))
    }
}

impl Default for DpbMarking {
    fn default() -> Self {
        Self::MemoryManagement(RefMarking::None)
    }
}

impl fmt::Display for RefMarking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("No marking"),
            Self::Idr { .. } => f.write_str("IDR reset"),
            Self::Sliding => f.write_str("Sliding window"),
            Self::Adaptive(ops) => {
                f.write_str("Adaptive")?;
                for op in ops {
                    f.write_str(" · MMCO ")?;
                    match op {
                        Mmco::ForgetShort(d) => write!(f, "1 drop ST Δ{d}")?,
                        Mmco::ForgetLong(i) => write!(f, "2 drop LT {i}")?,
                        Mmco::AssignLong { difference, index } => {
                            write!(f, "3 ST Δ{difference} → LT {index}")?
                        }
                        Mmco::SetMaxLongPlusOne(n) => write!(f, "4 LT indices < {n}")?,
                        Mmco::Reset => f.write_str("5 reset")?,
                        Mmco::MarkLong(i) => write!(f, "6 current → LT {i}")?,
                    }
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for DpbMarking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemoryManagement(marking) => marking.fmt(f),
            Self::TopFirst([top, bottom]) => write!(f, "Top · {top} / Bottom · {bottom}"),
            Self::BottomFirst([bottom, top]) => write!(f, "Bottom · {bottom} / Top · {top}"),
            Self::RandomAccessReset => f.write_str("Random access reset"),
            Self::ReferenceSet => f.write_str("RPS marking"),
            Self::SkippedRasl => f.write_str("Skipped RASL · Decoded buffer unchanged"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DpbTransition {
    pub before: Arc<[DpbEntry]>,
    pub after: Arc<[DpbEntry]>,
    pub marking: DpbMarking,
}

impl DpbTransition {
    pub fn capture(
        previous: &mut Arc<[DpbEntry]>,
        marking: DpbMarking,
        entries: impl Iterator<Item = DpbEntry>,
    ) -> Self {
        let before = previous.clone();
        // Inferred pictures can evict references even before a non-reference
        // picture. Reuse the snapshot only when the actual entries agree.
        let mut entries = entries.peekable();
        let prefix = before
            .iter()
            .take_while(|entry| entries.next_if_eq(*entry).is_some())
            .count();
        if prefix != before.len() || entries.peek().is_some() {
            *previous = before[..prefix].iter().copied().chain(entries).collect();
        }
        Self {
            before,
            after: previous.clone(),
            marking,
        }
    }

    /// Match on stream-local identity. The codec can reorder its buffer during
    /// removal, and independent pictures can share a POC or a slot number.
    pub fn changes(&self) -> impl Iterator<Item = DpbChange> + '_ {
        let prior = self.before.iter().map(|entry| {
            let kind = match self.after.iter().find(|e| e.frame == entry.frame) {
                None => DpbAction::Released,
                Some(e) if e.slot == entry.slot => DpbAction::Retained,
                Some(e) => DpbAction::Remarked(e.slot),
            };
            DpbChange {
                entry: *entry,
                kind,
            }
        });
        let added = self
            .after
            .iter()
            .filter(|entry| !self.before.iter().any(|e| e.frame == entry.frame))
            .map(|entry| DpbChange {
                entry: *entry,
                kind: DpbAction::Added,
            });
        prior.chain(added)
    }
}

/// One row per real retained, released, promoted or newly buffered picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DpbChange {
    pub entry: DpbEntry,
    pub kind: DpbAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DpbAction {
    Added,
    Released,
    Retained,
    Remarked(DpbSlot),
}

impl fmt::Display for DpbChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let DpbEntry {
            frame: FrameId(id),
            slot,
        } = self.entry;
        match self.kind {
            DpbAction::Added => write!(f, "+ #{id} {slot}"),
            DpbAction::Released => write!(f, "− #{id} {slot}"),
            DpbAction::Remarked(to) => write!(f, "#{id} {slot} → {to}"),
            DpbAction::Retained => write!(f, "#{id} {slot}"),
        }
    }
}

impl fmt::Display for DpbTransition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Reference DPB {} → {} · {}",
            self.before.len(),
            self.after.len(),
            self.marking
        )?;
        for change in self.changes() {
            write!(f, " · {change}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_can_evict_a_reference_before_a_picture_without_marking() {
        let old = DpbEntry {
            frame: FrameId(3),
            slot: DpbSlot::NumberedShort(0, SampleRows::BottomField),
        };
        for marking in [
            DpbMarking::MemoryManagement(RefMarking::None),
            DpbMarking::TopFirst([RefMarking::None, RefMarking::None]),
            DpbMarking::BottomFirst([RefMarking::None, RefMarking::None]),
        ] {
            let mut previous = Arc::from([old]);
            let delta = DpbTransition::capture(&mut previous, marking, std::iter::empty());
            assert!(delta.after.is_empty());
            assert!(previous.is_empty());
            assert_eq!(delta.changes().next().unwrap().kind, DpbAction::Released);
        }
    }

    #[test]
    fn promotion_matches_picture_identity_after_the_dpb_is_reordered() {
        let old = DpbEntry {
            frame: FrameId(10),
            slot: DpbSlot::NumberedShort(0, SampleRows::Frame),
        };
        let promoted = DpbEntry {
            slot: DpbSlot::NumberedLong(1, SampleRows::Frame),
            ..old
        };
        let current = DpbEntry {
            frame: FrameId(11),
            slot: DpbSlot::NumberedShort(1, SampleRows::Frame),
        };
        let mut previous = Arc::from([old]);
        let delta = DpbTransition::capture(
            &mut previous,
            DpbMarking::MemoryManagement(RefMarking::Adaptive(vec![
                Mmco::SetMaxLongPlusOne(3),
                Mmco::AssignLong {
                    difference: 1,
                    index: 1,
                },
            ])),
            [current, promoted].into_iter(),
        );
        assert_eq!(
            delta.changes().map(|c| c.kind).collect::<Vec<_>>(),
            [
                DpbAction::Remarked(DpbSlot::NumberedLong(1, SampleRows::Frame)),
                DpbAction::Added,
            ]
        );
        assert!(delta.to_string().contains("#10 ST 0 → LT 1"));
        let untouched = DpbTransition::capture(
            &mut previous,
            DpbMarking::MemoryManagement(RefMarking::None),
            [current, promoted].into_iter(),
        );
        assert!(Arc::ptr_eq(&delta.after, &untouched.before));
        assert!(Arc::ptr_eq(&untouched.before, &untouched.after));
    }
}
