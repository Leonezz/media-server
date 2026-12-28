//! On-demand evidence projections. Source coordinates belong to the current
//! snapshot. A missing association never means a zero measurement.
use std::ops::Range;

use serde::Serialize;

mod fields;
pub use fields::{
    EvidenceFields, EvidenceRole, FieldEvidence, FieldOccurrence, FieldResolution,
    InspectionEvidence, IssueInputs, RecordFingerprint,
};

use crate::{
    AnalysisSession, BoundState, FrameId, LengthFailure, LengthFailures, StateBinding, StateChange,
    StateOrigin, WidthDeclaration, WireSegment,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    Observed,
    Declared,
    Resolved,
    Derived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Fact<T> {
    pub basis: Basis,
    pub value: T,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingCoverage {
    Unavailable,
    Partial,
    Exact,
}

/// Only a verified intersection is a wire location. In particular this
/// projection cannot join separated pieces across an HTTP delimiter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrefixEvidence {
    pub media: Range<usize>,
    pub wire_coverage: MappingCoverage,
    pub wire_rx: Vec<WireSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PayloadShortfall {
    pub prefix: PrefixEvidence,
    #[serde(flatten)]
    pub lengths: LengthEvidence,
}

/// A declaration can be compared to the available bytes only at a known
/// payload boundary. All consumers use the same checked difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LengthEvidence {
    pub declared_bytes: Fact<usize>,
    pub available_bytes: Fact<usize>,
    pub missing_bytes: Fact<usize>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FramingEvidence<'a> {
    Declaration {
        change: &'a StateChange<u8>,
        users: usize,
    },
    Sample {
        /// Boundary established by the reader, excluding container headers.
        payload_media: Range<usize>,
        binding: Fact<&'a StateBinding<u8>>,
        declaration: Option<&'a StateChange<u8>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<&'a WidthDeclaration>,
        last_rejection: Option<&'a StateChange<u8>>,
        /// Raw failure ranges stay in the local sample payload domain.
        failures: Option<&'a LengthFailures>,
        shortfall: Option<PayloadShortfall>,
    },
}

impl AnalysisSession {
    pub fn framing_evidence(&self, record: FrameId) -> Option<FramingEvidence<'_>> {
        let index = self.framing()?;
        if let Some(change) = index.widths.change(record) {
            return Some(FramingEvidence::Declaration {
                change,
                users: index.widths.users(record)?.len(),
            });
        }
        let BoundState {
            binding,
            declaration,
            last_rejection,
        } = index.widths.resolve(record)?;
        Some(FramingEvidence::Sample {
            payload_media: self.frame(record)?.payload_range.clone(),
            binding: Fact {
                basis: Basis::Resolved,
                value: binding,
            },
            declaration,
            description: match binding.state.origin {
                StateOrigin::Description { id } => index.description(id),
                _ => None,
            },
            last_rejection,
            failures: index.failures(record),
            shortfall: self.payload_shortfall(record),
        })
    }

    /// Locate the prefix and quantities without reading transport data.
    /// The overview and selection paths don't need to verify packet bytes.
    pub fn length_shortfall(&self, record: FrameId) -> Option<(Range<usize>, LengthEvidence)> {
        let frame = self.frame(record)?;
        // Local offsets cannot be projected as a continuous media interval
        // when a sample has been assembled from several extents.
        if self.queries().sample_fragments(record).is_some() {
            return None;
        }
        let (relative, declared, available) = if let Some(index) = self.framing()
            && index.widths.binding(record).is_some()
        {
            let LengthFailure::ShortPayload {
                prefix,
                declared,
                available,
            } = index.failures(record)?.terminal.as_ref()?
            else {
                return None;
            };
            if prefix.end != available.start || available.end != frame.payload_range.len() {
                return None;
            }
            (prefix.clone(), *declared, available.len())
        } else {
            // Older container projections supply the verified indexed tail.
            let (declared, available) = self.truncated_length(record)?;
            let end = frame.payload_range.len().checked_sub(available)?;
            let width = usize::from(self.sample_length_width(record)?);
            (
                end.checked_sub(width)?..end,
                usize::try_from(declared).ok()?,
                available,
            )
        };
        let missing = declared.checked_sub(available)?;
        if missing == 0 || relative.is_empty() || relative.end > frame.payload_range.len() {
            return None;
        }
        let media = frame.payload_range.start.checked_add(relative.start)?
            ..frame.payload_range.start.checked_add(relative.end)?;
        Some((
            media,
            LengthEvidence {
                declared_bytes: Fact {
                    basis: Basis::Declared,
                    value: declared,
                },
                available_bytes: Fact {
                    basis: Basis::Observed,
                    value: available,
                },
                missing_bytes: Fact {
                    basis: Basis::Derived,
                    value: missing,
                },
            },
        ))
    }

    pub fn payload_shortfall(&self, record: FrameId) -> Option<PayloadShortfall> {
        let (media, lengths) = self.length_shortfall(record)?;
        let wire_rx = self.wire_media_spans(media.clone());
        let wire_coverage = if wire_rx.is_empty() {
            MappingCoverage::Unavailable
        } else if wire_rx.iter().map(|part| part.media.len()).sum::<usize>() == media.len() {
            MappingCoverage::Exact
        } else {
            MappingCoverage::Partial
        };
        Some(PayloadShortfall {
            prefix: PrefixEvidence {
                media,
                wire_coverage,
                wire_rx,
            },
            lengths,
        })
    }
}
