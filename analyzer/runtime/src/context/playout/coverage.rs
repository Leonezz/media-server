//! Resolve ownership only inside gaps in the analysis. The forward clock
//! determines packet positions. It cannot revoke unrelated samples.
use super::{AudioContextError, FrameId, MAX_REGIONS, Patch, Range};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Empty,
    Trimmed,
    Placed,
    Unavailable,
}

#[derive(Clone, Copy)]
pub(super) struct Claim {
    pub frame: FrameId,
    pub kind: Kind,
}

impl Claim {
    // The selected record keeps its whole audible interval. A timed
    // short/damaged signal cannot become an empty frame just because a
    // later record starts inside it. Respect the measurement's choice of
    // packet on the far side of the selection.
    fn yields_to(self, new: Self, selected: FrameId, reversed: bool) -> bool {
        if self.frame == selected {
            return false;
        }
        // Only audible samples compete for the selected packet. A cut
        // does not confer ownership, even when its packet is selected.
        if new.frame == selected && new.kind != Kind::Trimmed {
            return true;
        }
        if self.kind == Kind::Unavailable {
            return false;
        }
        if self.kind == Kind::Placed && new.frame > selected {
            return false;
        }
        // A leading trim can reverse audible starts. A reordered loss
        // cannot both lose the overlap and erase its owner's prior tail.
        !reversed || matches!(new.kind, Kind::Placed | Kind::Unavailable)
    }
}

struct Run {
    end: usize,
    claim: Claim,
    // Empty for silence. Nonempty slices partition the same bounded
    // budget as the measured window, including during repeated overlaps.
    values: Vec<f32>,
}

pub(super) struct Coverage {
    selected: FrameId,
    stride: usize,
    runs: BTreeMap<usize, Run>,
}

impl Coverage {
    pub(super) fn new(selected: FrameId, stride: usize) -> Self {
        Self {
            selected,
            stride,
            runs: BTreeMap::new(),
        }
    }

    // Split at most the two edges of a winning interval. Both surviving
    // sides retain their channel stride and original frame identity.
    fn split(&mut self, at: usize) {
        let Some((&start, run)) = self.runs.range_mut(..at).next_back() else {
            return;
        };
        if run.end <= at {
            return;
        }
        let values = if run.values.is_empty() {
            Vec::new()
        } else {
            let right = run.values.split_off((at - start) * self.stride);
            if run.values.len() < run.values.capacity() / 2 {
                run.values.shrink_to_fit();
            }
            right
        };
        let right = Run {
            end: run.end,
            claim: run.claim,
            values,
        };
        run.end = at;
        self.runs.insert(at, right);
    }

    pub(super) fn place(
        &mut self,
        claim: Claim,
        range: Range<usize>,
        reversed: bool,
        values: &[f32],
    ) -> Result<(), AudioContextError> {
        if range.is_empty() {
            return Ok(());
        }
        let mut start = range.start;
        let first = self
            .runs
            .range(..=start)
            .next_back()
            .map_or(start, |(&key, _)| key);
        let mut parts = Vec::new();
        for (&at, run) in self.runs.range(first..range.end) {
            if run.end <= start || run.claim.yields_to(claim, self.selected, reversed) {
                continue;
            }
            if at > start {
                parts.push(start..at);
            }
            start = run.end;
        }
        if start < range.end {
            parts.push(start..range.end);
        }
        for part in parts {
            self.split(part.start);
            self.split(part.end);
            while let Some((&at, _)) = self.runs.range(part.clone()).next() {
                self.runs.remove(&at);
            }
            // A leading trim clears the old tail without reserving the
            // hole against an independent, later audible interval.
            let clearing = claim.kind == Kind::Trimmed;
            if self.runs.len() + usize::from(!clearing) > MAX_REGIONS {
                return Err(AudioContextError::PlayoutLimit(claim.frame));
            }
            if clearing {
                continue;
            }
            let values = if values.is_empty() {
                Vec::new()
            } else {
                let first = (part.start - range.start) * self.stride;
                let slice = &values[first..first + part.len() * self.stride];
                if slice.iter().any(|&v| v != 0.) {
                    slice.to_vec()
                } else {
                    Vec::new()
                }
            };
            self.runs.insert(
                part.start,
                Run {
                    end: part.end,
                    claim,
                    values,
                },
            );
        }
        Ok(())
    }

    // Coalesce adjacent pieces of one frame for source clipping only.
    // Keep device samples split at signal and synthesis boundaries: a
    // silent tail adjacent to a nonzero prefix is not a replacement.
    pub(super) fn finish(self, patches: &mut Vec<Patch>) -> BTreeMap<FrameId, Vec<Range<usize>>> {
        let mut owners: BTreeMap<FrameId, Vec<Range<usize>>> = BTreeMap::new();
        for (start, run) in self.runs {
            let ranges = owners.entry(run.claim.frame).or_default();
            if let Some(range) = ranges.last_mut()
                && start == range.end
            {
                range.end = run.end;
            } else {
                ranges.push(start..run.end);
            }
            if run.values.iter().any(|&v| v != 0.) {
                patches.push(Patch {
                    samples: start..run.end,
                    values: run.values,
                });
            }
        }
        owners
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cutting_an_interval_keeps_both_channel_offsets_and_drops_silent_sides() {
        for cut in 1..8 {
            for end in cut + 1..=8 {
                let mut coverage = Coverage::new(FrameId(2), 2);
                let input: Vec<_> = (0..8).flat_map(|v| [v as f32, -(v as f32)]).collect();
                coverage
                    .place(
                        Claim {
                            frame: FrameId(1),
                            kind: Kind::Empty,
                        },
                        0..8,
                        false,
                        &input,
                    )
                    .unwrap();
                coverage
                    .place(
                        Claim {
                            frame: FrameId(2),
                            kind: Kind::Unavailable,
                        },
                        cut..end,
                        false,
                        &[],
                    )
                    .unwrap();
                let mut patches = Vec::new();
                let owners = coverage.finish(&mut patches);
                assert_eq!(
                    owners[&FrameId(2)].as_slice(),
                    std::slice::from_ref(&(cut..end))
                );
                let mut expected = Vec::from_iter(std::iter::once(0..cut));
                if end < 8 {
                    expected.push(end..8);
                }
                assert_eq!(owners[&FrameId(1)], expected);
                expected.retain(|r| r.end > 1);
                assert_eq!(patches.len(), expected.len());
                for (patch, range) in patches.iter().zip(expected) {
                    assert_eq!(patch.samples, range);
                    assert_eq!(patch.values, input[range.start * 2..range.end * 2]);
                }
            }
        }
    }

    #[test]
    fn only_audible_parts_of_the_selection_have_absolute_priority() {
        let selected = FrameId(2);
        let earlier = Claim {
            frame: FrameId(1),
            kind: Kind::Unavailable,
        };
        for kind in [Kind::Empty, Kind::Placed, Kind::Unavailable] {
            let current = Claim {
                frame: selected,
                kind,
            };
            for reversed in [true, false] {
                assert!(earlier.yields_to(current, selected, reversed));
                for next in [Kind::Empty, Kind::Placed, Kind::Unavailable, Kind::Trimmed] {
                    let later = Claim {
                        frame: FrameId(3),
                        kind: next,
                    };
                    assert!(!current.yields_to(later, selected, reversed));
                    assert!(!earlier.yields_to(later, selected, reversed));
                }
                assert!(!earlier.yields_to(
                    Claim {
                        frame: selected,
                        kind: Kind::Trimmed
                    },
                    selected,
                    reversed
                ));
            }
        }
    }

    #[test]
    fn a_new_claim_can_own_several_disjoint_ranges_across_protected_signals() {
        let mut coverage = Coverage::new(FrameId(0), 1);
        for (n, r) in [(1, 7..9), (2, 1..3), (3, 4..6)] {
            coverage
                .place(
                    Claim {
                        frame: FrameId(n),
                        kind: Kind::Unavailable,
                    },
                    r,
                    false,
                    &[],
                )
                .unwrap();
        }
        coverage
            .place(
                Claim {
                    frame: FrameId(4),
                    kind: Kind::Placed,
                },
                0..10,
                false,
                &[1.; 10],
            )
            .unwrap();
        coverage
            .place(
                Claim {
                    frame: FrameId(5),
                    kind: Kind::Empty,
                },
                0..11,
                false,
                &[2.; 11],
            )
            .unwrap();
        let mut patches = Vec::new();
        let owners = coverage.finish(&mut patches);
        assert_eq!(owners[&FrameId(4)], [0..1, 3..4, 6..7, 9..10]);
        assert_eq!(
            owners[&FrameId(5)].as_slice(),
            std::slice::from_ref(&(10..11))
        );
        assert_eq!(
            patches
                .iter()
                .flat_map(|p| p.values.iter().copied())
                .collect::<Vec<_>>(),
            [1., 1., 1., 1., 2.]
        );
    }
}
