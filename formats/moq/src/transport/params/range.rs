//! MOQT §§3.3.2, 8.6 and 9.19.10–14. Keep range deltas, including the
//! absent last end, until the request owner can reject a bad filter on its
//! own stream. An invalid filter is not an error on every request in the session.
use std::collections::HashSet;

use wire_codec::{ByteCursor, ByteWriter, FieldSpec, WireSchema};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    transport::error_codes::RequestErrorCode,
    transport::kvp::PropertyType,
};

use super::{MessageParameter, ParameterType};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "moqt_filter_range", spec = media_standards::MOQT_23, syntax = "8.6")]
pub struct FilterRange {
    /// Offset from the preceding end, or zero for the first range's origin.
    #[wire(domain = Numeric)]
    pub start_delta: u64,
    /// Inclusive end minus this start. Only the final range can omit it.
    #[wire(domain = Numeric)]
    pub end_delta: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "moqt_range_filter", spec = media_standards::MOQT_23, syntax = "3.3.2", syntax = "8.6")]
pub struct RangeFilter {
    /// Identifier grouping filters that must all match within the same filter set.
    #[wire(domain = Identifier)]
    pub set_id: u8,
    /// Property code for object or track filters. Only even codes have numeric values suitable for a range.
    #[wire(values = PropertyType, reference(spec = media_standards::LOC_05, role = informative, clause = "2.3"))]
    pub property_type: Option<u64>,
    /// Ordered, inclusive value ranges expressed as deltas from the preceding boundary.
    #[wire(domain = Structure)]
    pub ranges: Vec<FilterRange>,
}

impl ParameterType {
    fn is_property_filter(self) -> bool {
        matches!(self, Self::ObjectPropertyFilter | Self::TrackPropertyFilter)
    }
}

impl RangeFilter {
    /// Test a value without ever treating malformed or overflowing ranges as a match.
    pub fn matches(&self, value: u64) -> bool {
        let mut matched = false;
        self.walk(u64::MAX, |start, end| {
            matched |= (start..=end).contains(&value)
        })
        .is_ok()
            && matched
    }

    fn walk(&self, max: u64, mut visit: impl FnMut(u64, u64)) -> Result<(), RequestErrorCode> {
        let mut base = 0u64;
        for (i, r) in self.ranges.iter().enumerate() {
            let start = base
                .checked_add(r.start_delta)
                .ok_or(RequestErrorCode::InvalidFilter)?;
            let end = match r.end_delta {
                Some(delta) => start
                    .checked_add(delta)
                    .ok_or(RequestErrorCode::InvalidFilter)?,
                None if i + 1 == self.ranges.len() => max,
                None => return Err(RequestErrorCode::InvalidFilter),
            };
            if start > max || end > max {
                return Err(RequestErrorCode::InvalidFilter);
            }
            visit(start, end);
            base = end;
        }
        Ok(())
    }

    fn validate(&self, kind: ParameterType) -> Result<(), RequestErrorCode> {
        if self.ranges.is_empty()
            || self.property_type.is_some() != kind.is_property_filter()
            || self.property_type.is_some_and(|n| n % 2 != 0)
        {
            return Err(RequestErrorCode::InvalidFilter);
        }
        let max = if kind == ParameterType::PriorityFilter {
            u8::MAX.into()
        } else {
            u64::MAX
        };
        self.walk(max, |_, _| {})
    }

    pub(super) fn decode<C: ByteCursor>(
        c: &mut C,
        kind: ParameterType,
        field: FieldSpec,
        len: usize,
    ) -> MoqFormatResult<Option<Self>> {
        if len == 0 {
            return Ok(None);
        }
        c.sub_bytes(field, len, |value| {
            let set_id = value.u8(Self::F.set_id)?;
            let property_type = kind
                .is_property_filter()
                .then(|| value.vi64(Self::F.property_type))
                .transpose()?;
            let mut ranges = Vec::new();
            while value.has_remaining() {
                let r = value.scope_indexed(Self::F.ranges, ranges.len() as u32, |item| {
                    let start_delta = item.vi64(FilterRange::F.start_delta)?;
                    let end_delta = item
                        .has_remaining()
                        .then(|| item.vi64(FilterRange::F.end_delta))
                        .transpose()?;
                    Ok::<_, MoqFormatError>(FilterRange {
                        start_delta,
                        end_delta,
                    })
                })?;
                ranges.push(r);
            }
            Ok(Some(Self {
                set_id,
                property_type,
                ranges,
            }))
        })
    }

    pub(super) fn encode(filter: Option<&Self>, w: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let Some(filter) = filter else {
            w.write_vi64(0);
            return Ok(());
        };
        w.try_with_vi64_len(usize::MAX, |value| {
            value.write_u8(filter.set_id);
            if let Some(key) = filter.property_type {
                value.write_vi64(key);
            }
            for r in &filter.ranges {
                value.write_vi64(r.start_delta);
                if let Some(delta) = r.end_delta {
                    value.write_vi64(delta);
                }
            }
            Ok::<(), MoqFormatError>(())
        })?;
        Ok(())
    }
}

impl MessageParameter {
    /// Check per-scope repetition rules and the negotiated aggregate limit.
    /// FILL_PARAMETERS applies to its own fetch, with its own parameter scope.
    pub fn validate_filter_ranges(parameters: &[Self], limit: u64) -> Result<(), RequestErrorCode> {
        let mut seen = HashSet::new();
        let mut remaining = limit;
        for parameter in parameters {
            let filter = match parameter {
                Self::FillParameters(inner) => {
                    if inner.iter().any(|p| matches!(p, Self::FillParameters(_))) {
                        return Err(RequestErrorCode::InvalidFilter);
                    }
                    Self::validate_filter_ranges(inner, limit)?;
                    continue;
                }
                Self::SubgroupFilter(f)
                | Self::ObjectIdFilter(f)
                | Self::PriorityFilter(f)
                | Self::TrackPropertyFilter(f)
                | Self::ObjectPropertyFilter(f) => f.as_ref(),
                _ => continue,
            };
            if limit == 0 {
                return Err(RequestErrorCode::InvalidFilter);
            }
            let kind = parameter.parameter_type();
            let identity = filter.map(|f| (f.set_id, f.property_type));
            if !seen.insert((kind, identity)) {
                return Err(RequestErrorCode::InvalidFilter);
            }
            if let Some(f) = filter {
                f.validate(kind)?;
                remaining = remaining
                    .checked_sub(f.ranges.len() as u64)
                    .ok_or(RequestErrorCode::InvalidFilter)?;
            }
        }
        Ok(())
    }
}
