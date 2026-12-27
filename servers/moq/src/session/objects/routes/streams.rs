//! A subgroup can arrive over several publishers or replacement QUIC streams.
//! Only an identical upstream stream can prove adjacency across an ID gap.
use super::*;
use moq_formats::primitives::ObjectId;
use moq_quinn_proto::StreamId;

pub(super) type Origin = (Key, StreamId);
pub(super) type Subgroup = (GroupId, SubgroupId);

#[derive(Default)]
pub(super) struct Inputs(HashMap<Origin, (Subgroup, ObjectId)>);

#[derive(Clone, Copy)]
pub(super) struct Segment {
    origin: Origin,
    subgroup: Subgroup,
    previous: Option<ObjectId>,
    last: ObjectId,
    end_of_group_on_fin: bool,
}

impl Inputs {
    // Count actual upstream streams, including duplicates. Otherwise a second
    // publisher could supply an unbounded number of apparent predecessors.
    pub(super) fn observe(
        &mut self,
        origin: Origin,
        subgroup: Subgroup,
        last: ObjectId,
        end_of_group_on_fin: bool,
    ) -> Option<Segment> {
        if self.0.len() >= cache::MAX_ITEMS && !self.0.contains_key(&origin) {
            return None;
        }
        let previous = self.0.insert(origin, (subgroup, last)).map(|(_, id)| id);
        Some(Segment {
            origin,
            subgroup,
            previous,
            last,
            end_of_group_on_fin,
        })
    }

    pub(super) fn remove(&mut self, origin: Origin) -> Option<(Subgroup, ObjectId, bool)> {
        let (group, last) = self.0.remove(&origin)?;
        let final_input = !self.0.values().any(|(other, _)| *other == group);
        Some((group, last, final_input))
    }

    pub(super) fn owned_by(&self, source: Key) -> Vec<Origin> {
        self.0
            .keys()
            .filter(|(key, _)| *key == source)
            .copied()
            .collect()
    }
}

impl Segment {
    fn follows(self, prior: Self) -> bool {
        prior.end_of_group_on_fin == self.end_of_group_on_fin
            && self.last > prior.last
            && (prior.last.0.checked_add(1) == Some(self.last.0)
                || self.origin == prior.origin && self.previous == Some(prior.last))
    }
}

#[derive(Clone, Copy)]
enum Cursor {
    Open {
        tail: Segment,
        missing: Option<ObjectId>,
    },
    // A paused reader may have no stream yet. Only a reader which has
    // actually opened one needs its STOP_SENDING marker released on FIN.
    Omitted {
        through: ObjectId,
        opened: bool,
    },
}

// At most one cursor per active subgroup, bounded by Inputs and dropped
// together with its reader. The last input always removes the cursor.
#[derive(Default)]
pub(super) struct Outputs(HashMap<Subgroup, Cursor>);

pub(super) enum Forward {
    Send,
    Restart(Subgroup),
    Interrupt(Subgroup),
}

pub(super) enum Close {
    Finish,
    Reset(Reset),
    ResetThenRelease,
}

impl Outputs {
    pub(super) fn route(
        &mut self,
        next: Segment,
        range: SubscriptionRange,
        paused: bool,
    ) -> Option<Forward> {
        let group = next.subgroup;
        let selected = |object| {
            let at = Location {
                group: group.0,
                object,
            };
            range.permits(at, at)
        };
        let prior = self.0.get(&group).copied();
        let permitted = selected(next.last);
        if paused || !permitted {
            // A prefix outside the selected interval is not a lost object.
            let (through, opened) = match prior {
                None if !permitted => return None,
                Some(Cursor::Open { tail, .. }) if !permitted && next.last <= tail.last => {
                    return None;
                }
                Some(Cursor::Open { tail, missing }) => {
                    (tail.last.max(missing.unwrap_or(tail.last)), true)
                }
                Some(Cursor::Omitted { through, opened }) => (through, opened),
                None => (next.last, false),
            };
            self.0.insert(
                group,
                Cursor::Omitted {
                    through: through.max(next.last),
                    opened,
                },
            );
            return matches!(prior, Some(Cursor::Open { .. })).then_some(Forward::Interrupt(group));
        }

        let (action, missing) = match prior {
            Some(Cursor::Open { tail, missing }) if !next.follows(tail) => {
                // A reset invalidates the old prefix. A later explicit start
                // beyond the missing range permits clean FIN again (§11.3.2).
                let through = tail.last.max(ObjectId(next.last.0.saturating_sub(1)));
                (Forward::Restart(group), missing.max(Some(through)))
            }
            Some(Cursor::Open { missing, .. }) => (Forward::Send, missing),
            Some(Cursor::Omitted { through, .. }) => (Forward::Send, Some(through)),
            None => (Forward::Send, None),
        };
        let missing = missing.filter(|&id| id >= next.last || selected(id));
        self.0.insert(
            group,
            Cursor::Open {
                tail: next,
                missing,
            },
        );
        Some(action)
    }

    pub(super) fn end(
        &mut self,
        origin: Origin,
        group: Subgroup,
        last: ObjectId,
        reset: Option<Reset>,
        final_input: bool,
    ) -> Option<Close> {
        let cursor = self.0.get(&group).copied()?;
        match cursor {
            Cursor::Open { tail, .. } if tail.origin != origin => None,
            Cursor::Open { tail, missing } => {
                self.0.remove(&group);
                if let Some(code) = reset {
                    if !final_input {
                        self.0.insert(
                            group,
                            Cursor::Omitted {
                                through: last.max(missing.unwrap_or(last)),
                                opened: true,
                            },
                        );
                    }
                    return Some(Close::Reset(code));
                }
                if tail.last == last && missing.is_none() {
                    Some(Close::Finish)
                } else {
                    Some(Close::ResetThenRelease)
                }
            }
            Cursor::Omitted { opened, .. } if final_input => {
                self.0.remove(&group);
                (opened && reset.is_none()).then_some(Close::Finish)
            }
            Cursor::Omitted { .. } => None,
        }
    }
}
