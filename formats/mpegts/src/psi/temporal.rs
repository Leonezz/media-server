//! H.222.0 V9 §§2.1.160–161, 2.23.1 and 2.23.3. A temporal elementary
//! stream owns whole temporal sublayers of a single VVC video stream.

use wire_codec::FieldSpec;

use super::{
    HierarchyDescriptor, HierarchyType, PmtStream, TsDescriptor, VvcTemporalRange,
    VvcVideoDescriptor, stream_type, vvc::MAX_TEMPORAL_ID,
};
use crate::{MpegTsFormatError as Error, MpegTsFormatResult as Result, Pid};

pub(super) const LAYER_COUNT: usize = MAX_TEMPORAL_ID as usize + 1;

pub(super) fn invalid(field: FieldSpec, value: impl Into<u64>, reason: &'static str) -> Error {
    Error::InvalidVvcProgram {
        field: field.descriptor().name,
        value: value.into(),
        reason,
    }
}

pub(super) fn check_pid(pid: Pid, duplicate: bool) -> Result<()> {
    if !pid.is_assignable() || duplicate {
        return Err(invalid(
            PmtStream::F.elementary_pid,
            pid.get(),
            "a VVC elementary stream requires a dedicated, assignable PID",
        ));
    }
    Ok(())
}

/// A fixed transmission plan for one video stream. The ranges include the
/// base PID and form a contiguous partition starting at TemporalId zero.
/// Indices 0 through N-1 are reserved for the plan in the destination PMT.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcTemporalPlan {
    ranges: Vec<(Pid, VvcTemporalRange)>,
}

impl VvcTemporalPlan {
    /// Accept pairs in any order. No packets or descriptors are emitted until
    /// every PID and every temporal boundary has been checked.
    pub fn try_new(
        base_pid: Pid,
        ranges: impl IntoIterator<Item = (Pid, VvcTemporalRange)>,
    ) -> Result<Self> {
        check_pid(base_pid, false)?;
        let mut ordered = Vec::new();
        for (pid, range) in ranges {
            if ordered.len() == LAYER_COUNT {
                return Err(invalid(
                    PmtStream::F.elementary_pid,
                    pid.get(),
                    "more VVC elementary streams than temporal sublayers",
                ));
            }
            check_pid(pid, ordered.iter().any(|&(assigned, _)| pid == assigned))?;
            ordered.push((pid, range));
        }
        ordered.sort_unstable_by_key(|(_, range)| range.temporal_id_min());
        if ordered.first().map(|pair| pair.0) != Some(base_pid) {
            return Err(invalid(
                PmtStream::F.elementary_pid,
                base_pid.get(),
                "the base PID must carry TemporalId zero",
            ));
        }
        let mut next = 0;
        for &(_, range) in &ordered {
            if range.temporal_id_min() != next {
                return Err(invalid(
                    VvcTemporalRange::F.temporal_id_min,
                    range.temporal_id_min(),
                    "VVC temporal ranges must start at zero and be contiguous without overlap",
                ));
            }
            next = range.temporal_id_max() + 1;
        }
        Ok(Self { ranges: ordered })
    }

    pub fn base_pid(&self) -> Pid {
        self.ranges[0].0
    }

    /// The base followed by the temporal subsets in ascending TemporalId order.
    pub fn ranges(&self) -> &[(Pid, VvcTemporalRange)] {
        &self.ranges
    }

    pub fn pid_for_temporal_id(&self, tid: u8) -> Option<Pid> {
        self.ranges
            .iter()
            .find_map(|&(pid, range)| (tid <= range.temporal_id_max()).then_some(pid))
    }

    /// Emit the per-ES video declaration, binding any omitted bounds to this
    /// PID's range. A conflicting caller-supplied declaration is an error.
    pub fn pmt_stream(&self, pid: Pid, mut descriptor: VvcVideoDescriptor) -> Result<PmtStream> {
        let Some(index) = self.ranges.iter().position(|pair| pair.0 == pid) else {
            return Err(invalid(
                PmtStream::F.elementary_pid,
                pid.get(),
                "PID is absent from the VVC temporal plan",
            ));
        };
        let range = self.ranges[index].1;
        if let Some(declared) = descriptor.temporal_range {
            for (field, value, expected) in [
                (
                    VvcTemporalRange::F.temporal_id_min,
                    declared.temporal_id_min(),
                    range.temporal_id_min(),
                ),
                (
                    VvcTemporalRange::F.temporal_id_max,
                    declared.temporal_id_max(),
                    range.temporal_id_max(),
                ),
            ] {
                if value != expected {
                    return Err(invalid(
                        field,
                        value,
                        "video descriptor conflicts with the VVC temporal plan",
                    ));
                }
            }
        }
        descriptor.temporal_range = Some(range);
        let base = index == 0;
        let mut descriptors = Vec::new();
        if self.ranges.len() > 1 {
            // Table 2-49. For a base layer the embedded index is undefined.
            // Enhancement streams each depend on the preceding representation.
            let index = index as u8;
            descriptors.push(TsDescriptor::Hierarchy(HierarchyDescriptor {
                no_view_scalability_flag: true,
                no_temporal_scalability_flag: base,
                no_spatial_scalability_flag: true,
                no_quality_scalability_flag: true,
                hierarchy_type: if base {
                    HierarchyType::BaseLayer
                } else {
                    HierarchyType::TemporalScalability
                },
                hierarchy_layer_index: index,
                tref_present_flag: true,
                hierarchy_embedded_layer_index: index.saturating_sub(1),
                hierarchy_channel: index,
            }));
        }
        descriptors.push(TsDescriptor::VvcVideo(descriptor));
        let stream = PmtStream {
            stream_type: if base {
                stream_type::VVC
            } else {
                stream_type::VVC_TEMPORAL_SUBSET
            },
            elementary_pid: pid,
            descriptors,
        };
        stream.encoded_len()?;
        Ok(stream)
    }
}
