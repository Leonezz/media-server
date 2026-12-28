//! Evidence for a reader-owned, replaceable value. The reader supplies each
//! decision and each actual use. This index never picks a nearby declaration
//! or decides whether a protocol permits fallback.
use std::ops::Range;

use crate::{FrameId, PacketId, SnapshotVec, TrackId};
use serde::Serialize;
use wire_codec::FieldSpec;

/// Coordinates are local to the sample payload. A short prefix supplies no
/// declared value. A full prefix followed by no data has zero available bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LengthFailure {
    IncompletePrefix {
        prefix: Range<usize>,
        expected: u8,
    },
    ShortPayload {
        prefix: Range<usize>,
        declared: usize,
        available: Range<usize>,
    },
    InvalidWidth {
        width: u8,
    },
}

/// Empty units have a known boundary and parsing can continue. Keep the
/// first one and its count independently of the single terminal failure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LengthFailures {
    pub first_empty: Option<Range<usize>>,
    pub empty_count: usize,
    pub terminal: Option<LengthFailure>,
}

impl LengthFailures {
    /// Terminal failures take precedence when the reader was able to
    /// advance past empty units. No invented prefix for an invalid width.
    pub(crate) fn affected_prefix(&self) -> Option<&Range<usize>> {
        match &self.terminal {
            Some(
                LengthFailure::IncompletePrefix { prefix, .. }
                | LengthFailure::ShortPayload { prefix, .. },
            ) => Some(prefix),
            Some(LengthFailure::InvalidWidth { .. }) => None,
            None => self.first_empty.as_ref(),
        }
    }
}

/// Non-temporal declarations are addressed by their containing packet,
/// session track, and entry number from the original grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct DescriptionId {
    pub packet: PacketId,
    pub track: TrackId,
    pub entry: u32,
}

/// The media range covers the decoder configuration, not a fabricated
/// frame or a field offset inferred from a later sample.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WidthDeclaration {
    pub id: DescriptionId,
    pub field: &'static str,
    pub media: Range<usize>,
    pub width: u8,
}

/// Readers can opt into prefix-width provenance independently of decoder
/// configuration. Successful reads occupy only the binding index.
#[derive(Debug, Clone, Default)]
pub struct FramingIndex {
    pub widths: StateHistory<u8>,
    failures: imbl::HashMap<FrameId, LengthFailures>,
    descriptions: imbl::HashMap<DescriptionId, (WidthDeclaration, SnapshotVec<FrameId>)>,
}

impl FramingIndex {
    /// Register once when the owning reader has validated the description.
    /// Revisiting the same immutable description retains its earlier users.
    pub fn define_width(
        &mut self,
        id: DescriptionId,
        field: FieldSpec,
        media: Range<usize>,
        width: u8,
    ) {
        self.descriptions.entry(id).or_insert_with(|| {
            (
                WidthDeclaration {
                    id,
                    field: field.descriptor().key,
                    media,
                    width,
                },
                SnapshotVec::default(),
            )
        });
    }

    pub fn description(&self, id: DescriptionId) -> Option<&WidthDeclaration> {
        self.descriptions
            .get(&id)
            .map(|(declaration, _)| declaration)
    }

    pub fn description_width(&self, id: DescriptionId) -> Option<u8> {
        Some(self.description(id)?.width)
    }

    pub fn description_users(&self, id: DescriptionId) -> Option<&SnapshotVec<FrameId>> {
        self.descriptions.get(&id).map(|(_, users)| users)
    }

    /// A sample explicitly names its description, which can be selected again
    /// after a switch. No declaration order or decoder generation participates.
    pub fn record_description_sample(
        &mut self,
        record: FrameId,
        field: FieldSpec,
        id: DescriptionId,
        failures: LengthFailures,
    ) {
        let Some((declaration, users)) = self.descriptions.get_mut(&id) else {
            return;
        };
        users.push(record);
        let state = StateVersion {
            value: declaration.width,
            origin: StateOrigin::Description { id },
            last_attempt: None,
        };
        self.record_sample(record, field, state, failures);
    }

    pub fn record_sample(
        &mut self,
        record: FrameId,
        field: FieldSpec,
        state: StateVersion<u8>,
        failures: LengthFailures,
    ) {
        self.widths.bind(record, field, state);
        if failures.terminal.is_some() || failures.first_empty.is_some() {
            self.failures.insert(record, failures);
        }
    }

    pub fn failures(&self, record: FrameId) -> Option<&LengthFailures> {
        self.failures.get(&record)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StateOrigin {
    Fallback,
    Declared { record: FrameId },
    Description { id: DescriptionId },
}

/// The most recent attempt can be rejected while the previous value stays
/// active. A fallback is distinct even if the same value is later declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StateVersion<T> {
    pub value: T,
    pub origin: StateOrigin,
    pub last_attempt: Option<FrameId>,
}

impl<T> StateVersion<T> {
    pub const fn fallback(value: T) -> Self {
        Self {
            value,
            origin: StateOrigin::Fallback,
            last_attempt: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StateDecision {
    Declared,
    Repeated,
    Replaced,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StateChange<T> {
    pub record: FrameId,
    /// Definition expected at this declaration. Rejection does not prove
    /// that the corresponding field was even present.
    pub field: &'static str,
    pub decision: StateDecision,
    /// No version exists before a first declaration without a fallback.
    pub before: Option<StateVersion<T>>,
    /// Some readers clear their active version on an invalid replacement.
    pub after: Option<StateVersion<T>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StateBinding<T> {
    pub field: &'static str,
    pub state: StateVersion<T>,
}

/// Only follows links saved by the state owner. No scan or interpretation
/// of the declaration's bytes is necessary to resolve a consumer.
#[derive(Debug, Clone, Copy)]
pub struct BoundState<'a, T> {
    pub binding: &'a StateBinding<T>,
    pub declaration: Option<&'a StateChange<T>>,
    pub last_rejection: Option<&'a StateChange<T>>,
}

#[derive(Debug, Clone)]
struct Run<T> {
    binding: StateBinding<T>,
    records: SnapshotVec<FrameId>,
}

/// Append in source record order, once per consuming record for this state
/// dimension. Store the binding once per run, never a syntax tree per frame.
#[derive(Debug, Clone)]
pub struct StateHistory<T> {
    changes: imbl::HashMap<FrameId, (StateChange<T>, SnapshotVec<FrameId>)>,
    runs: SnapshotVec<Run<T>>,
}

impl<T> Default for StateHistory<T> {
    fn default() -> Self {
        Self {
            changes: imbl::HashMap::new(),
            runs: SnapshotVec::default(),
        }
    }
}

impl<T: Copy + Eq> StateHistory<T> {
    /// Only a successful declaration establishes a new version, including
    /// the same scalar repeated in an otherwise different configuration.
    pub fn declare(
        &mut self,
        record: FrameId,
        field: FieldSpec,
        state: &mut StateVersion<T>,
        accepted: Option<T>,
    ) {
        let before = Some(*state);
        if let Some(value) = accepted {
            state.value = value;
            state.origin = StateOrigin::Declared { record };
        }
        state.last_attempt = Some(record);
        self.record_change(record, field, before, Some(*state), accepted);
    }

    /// Record a mandatory replacement. Unlike an optional update, rejection
    /// leaves the reader without a usable value, even after a valid version.
    pub fn replace(
        &mut self,
        record: FrameId,
        field: FieldSpec,
        state: &mut Option<StateVersion<T>>,
        accepted: Option<T>,
    ) {
        let before = *state;
        *state = accepted.map(|value| StateVersion {
            value,
            origin: StateOrigin::Declared { record },
            last_attempt: Some(record),
        });
        self.record_change(record, field, before, *state, accepted);
    }

    fn record_change(
        &mut self,
        record: FrameId,
        field: FieldSpec,
        before: Option<StateVersion<T>>,
        after: Option<StateVersion<T>>,
        accepted: Option<T>,
    ) {
        let decision = match accepted {
            Some(value) => match before {
                None
                | Some(StateVersion {
                    origin: StateOrigin::Fallback,
                    ..
                }) => StateDecision::Declared,
                Some(previous) if previous.value == value => StateDecision::Repeated,
                Some(_) => StateDecision::Replaced,
            },
            None => StateDecision::Rejected,
        };
        let change = StateChange {
            record,
            field: field.descriptor().key,
            decision,
            before,
            after,
        };
        self.changes
            .insert(record, (change, SnapshotVec::default()));
    }

    pub fn bind(&mut self, record: FrameId, field: FieldSpec, state: StateVersion<T>) {
        let binding = StateBinding {
            field: field.descriptor().key,
            state,
        };
        if let Some(run) = self.runs.last_mut()
            && run.binding == binding
        {
            run.records.push(record);
        } else {
            self.runs.push(Run {
                binding,
                records: vec![record].into(),
            });
        }
        if let StateOrigin::Declared { record: source } = state.origin
            && let Some((_, uses)) = self.changes.get_mut(&source)
        {
            uses.push(record);
        }
    }

    pub fn change(&self, record: FrameId) -> Option<&StateChange<T>> {
        self.changes.get(&record).map(|(change, _)| change)
    }

    pub fn binding(&self, record: FrameId) -> Option<&StateBinding<T>> {
        let index = self.runs.partition_point(|run| run.records[0] <= record);
        let run = self.runs.get(index.checked_sub(1)?)?;
        let pos = run.records.partition_point(|&id| id < record);
        (run.records.get(pos) == Some(&record)).then_some(&run.binding)
    }

    /// The declaration that established a value, even if a later attempt
    /// was rejected. A fallback has no source record.
    pub(crate) fn declaration(&self, origin: StateOrigin) -> Option<&StateChange<T>> {
        match origin {
            StateOrigin::Declared { record } => self.change(record),
            StateOrigin::Fallback | StateOrigin::Description { .. } => None,
        }
    }

    pub fn resolve(&self, record: FrameId) -> Option<BoundState<'_, T>> {
        let binding = self.binding(record)?;
        let declaration = self.declaration(binding.state.origin);
        let last_rejection = binding
            .state
            .last_attempt
            .and_then(|id| self.change(id))
            .filter(|change| change.decision == StateDecision::Rejected);
        Some(BoundState {
            binding,
            declaration,
            last_rejection,
        })
    }

    /// An unknown declaration has no answer. A known but unused declaration
    /// has an empty list. Callers can page the snapshot without scanning it.
    pub fn users(&self, record: FrameId) -> Option<&SnapshotVec<FrameId>> {
        self.changes.get(&record).map(|(_, uses)| uses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::WireSchema;

    #[derive(WireSchema)]
    #[wire(local, doc = "Example configuration history.")]
    #[wire_transient(input, local, doc = "Input declaring the configured value.")]
    #[wire_transient(consumer, local, doc = "Field using the active configuration.")]
    struct Example;

    #[test]
    fn mandatory_replacement_clears_the_version_and_preserves_past_consumers() {
        let mut history = StateHistory::default();
        let mut state = None;
        let f = Example::F;
        history.replace(FrameId(0), f.input, &mut state, Some(2u8));
        assert!(history.change(FrameId(0)).unwrap().before.is_none());
        history.bind(FrameId(1), f.consumer, state.unwrap());
        history.replace(FrameId(2), f.input, &mut state, None);
        let failure = history.change(FrameId(2)).unwrap();
        assert_eq!(
            failure.before.unwrap().origin,
            StateOrigin::Declared { record: FrameId(0) }
        );
        assert!(state.is_none() && failure.after.is_none());
        assert_eq!(failure.decision, StateDecision::Rejected);
        history.replace(FrameId(3), f.input, &mut state, Some(2));
        history.bind(FrameId(4), f.consumer, state.unwrap());
        assert_eq!(
            history.change(FrameId(3)).unwrap().decision,
            StateDecision::Declared
        );
        assert_eq!(history.users(FrameId(0)).unwrap()[0], FrameId(1));
        assert!(history.users(FrameId(2)).unwrap().is_empty());
        assert_eq!(history.users(FrameId(3)).unwrap()[0], FrameId(4));
    }

    #[test]
    fn interleaved_owners_and_rejected_updates_keep_exact_snapshot_links() {
        let mut history = StateHistory::default();
        let mut a = StateVersion::fallback(8_000u32);
        let mut b = a;
        let fields = Example::F;
        history.declare(FrameId(0), fields.input, &mut a, Some(48_000));
        history.declare(FrameId(1), fields.input, &mut b, Some(48_000));
        history.bind(FrameId(2), fields.consumer, a);
        let frozen = history.clone();
        history.bind(FrameId(4), fields.consumer, a);
        history.bind(FrameId(5), fields.consumer, b);
        history.declare(FrameId(6), fields.input, &mut a, None);
        history.bind(FrameId(7), fields.consumer, a);
        assert!(frozen.binding(FrameId(4)).is_none());
        assert_eq!(frozen.users(FrameId(0)).unwrap().len(), 1);
        assert_eq!(history.users(FrameId(0)).unwrap().len(), 3);
        assert_eq!(history.users(FrameId(1)).unwrap()[0], FrameId(5));
        assert!(history.users(FrameId(6)).unwrap().is_empty());
        assert!(history.users(FrameId(3)).is_none());
        assert!(history.binding(FrameId(3)).is_none());
        assert!(
            history
                .resolve(FrameId(2))
                .unwrap()
                .last_rejection
                .is_none()
        );
        let last = history.resolve(FrameId(7)).unwrap();
        assert_eq!(last.declaration.unwrap().record, FrameId(0));
        assert_eq!(last.last_rejection.unwrap().record, FrameId(6));
    }
}
