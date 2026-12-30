//! Complete-program checks for H.222.0 V9 §§2.1.160–161, 2.6.7, 2.6.130
//! and 2.23. A raw PMT remains inspectable even if its ES graph is incomplete.

use std::collections::BTreeMap;

use bytes::Buf;
use wire_codec::{
    BitPos, ByteCursor, ByteReader, FieldSpec, StructSchema, WireDecodeWith, WireInspectWith,
};

use super::{
    HierarchyDescriptor, PmtSection, PmtStream, TsDescriptor, VvcStreamType, VvcTemporalRange,
    VvcVideoDescriptor, extension_descriptor_tag,
    temporal::{LAYER_COUNT, check_pid, invalid},
};
use crate::{MpegTsFormatError as Error, MpegTsFormatResult as Result, Pid};

/// Request complete-program validation when reading or inspecting a PMT.
/// The default PMT reader preserves incomplete declarations for diagnostics.
#[derive(Debug, Clone, Copy)]
pub struct VvcProgramCheck;

/// One 0x33 elementary stream and any associated 0x34 temporal subsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcProgram<'a> {
    elements: Vec<VvcProgramElement<'a>>,
}

impl<'a> VvcProgram<'a> {
    pub fn base(&self) -> &'a PmtStream {
        self.elements[0].stream
    }

    /// Base first, followed by subsets in dependency order. Independent
    /// siblings with identical lower bounds retain PMT order. Use DTS for
    /// aggregation of access units, never this index or hierarchy_channel.
    pub fn elements(&self) -> &[VvcProgramElement<'a>] {
        &self.elements
    }

    /// Create independent observation state for this PMT generation.
    pub fn temporal_observations(&self) -> VvcTemporalObservations {
        let mut pids = [Pid::NULL; LAYER_COUNT];
        let mut rules = [Constraint::default(); LAYER_COUNT];
        let mut initial = [0; LAYER_COUNT];
        for (i, es) in self.elements.iter().enumerate() {
            pids[i] = es.stream.elementary_pid;
            initial[i] = es.possible;
            if let Some(pid) = es.predecessor {
                let slot = pids[..i]
                    .iter()
                    .position(|&p| p == pid)
                    .expect("earlier dependency");
                rules[i].predecessor = 1 << slot;
            }
            rules[i].min = es.temporal_range.map(VvcTemporalRange::temporal_id_min);
            rules[i].max = es.temporal_range.map(VvcTemporalRange::temporal_id_max);
        }
        VvcTemporalObservations {
            pids,
            rules,
            initial,
            possible: initial,
            count: self.elements.len(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcProgramElement<'a> {
    pub stream: &'a PmtStream,
    /// Exact declaration, if a VVC video descriptor supplied bounds.
    pub temporal_range: Option<VvcTemporalRange>,
    predecessor: Option<Pid>,
    possible: u8,
}

impl VvcProgramElement<'_> {
    /// Outer bounds of the feasible TemporalIds. For partially declared
    /// siblings use accepts_temporal_id to account for holes in this interval.
    pub fn temporal_bounds(&self) -> VvcTemporalRange {
        let min = self.possible.trailing_zeros() as u8;
        let max = self.possible.ilog2() as u8;
        VvcTemporalRange::try_new(min, max).expect("nonempty subset of legal VVC TemporalIds")
    }

    /// True if at least one partition of all declared streams assigns this
    /// TemporalId to this PID. Actual AU observations still have to agree.
    pub fn accepts_temporal_id(&self, tid: u8) -> bool {
        usize::from(tid) < LAYER_COUNT && self.possible & (1 << tid) != 0
    }
}

// Positions are recorded only on the checked tracing path. A declaration
// can point forward to an ES appearing arbitrarily late in the section.
#[derive(Default)]
pub(super) struct ProgramOrigins {
    section: usize,
    streams: Vec<StreamOrigin>,
}

#[derive(Default)]
struct StreamOrigin {
    start: usize,
    descriptors: Vec<(usize, usize)>,
}

impl ProgramOrigins {
    pub(super) fn stream(&mut self, start: usize) {
        self.streams.push(StreamOrigin {
            start,
            descriptors: Vec::new(),
        });
    }

    pub(super) fn descriptor(&mut self, start: usize, end: usize) {
        if let Some(es) = self.streams.last_mut() {
            es.descriptors.push((start, end));
        }
    }
}

struct Conflict {
    field: FieldSpec,
    start: BitPos,
    error: Error,
}

type Checked<T> = std::result::Result<T, Conflict>;

fn conflict(field: FieldSpec, value: u8, start: BitPos, reason: &'static str) -> Conflict {
    Conflict {
        field,
        start,
        error: invalid(field, value, reason),
    }
}

impl PmtSection {
    /// Resolve every VVC group in 0x33 PMT order. This operates on one program
    /// definition (§2.4.4.10) and accepts multiple unrelated video streams.
    pub fn vvc_programs(&self) -> Result<Vec<VvcProgram<'_>>> {
        // PMT fields are public. Apply the writer's descriptor validation
        // and size bound before constructing a graph from a hand-built PMT.
        self.section_lengths()?;
        resolve(self, &ProgramOrigins::default()).map_err(|issue| issue.error)
    }
}

impl WireInspectWith<VvcProgramCheck> for PmtSection {
    type Error = Error;
    const SCHEMA: &'static StructSchema = &PmtSection::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, _: VvcProgramCheck) -> Result<Self> {
        let mut origins = ProgramOrigins {
            section: c.current_byte_offset(),
            ..Default::default()
        };
        let pmt = Self::read_section(c, C::TRACING.then_some(&mut origins))?;
        resolve(&pmt, &origins)
            .map_err(|issue| c.field_error_at(issue.field, issue.start, issue.error))?;
        Ok(pmt)
    }
}

impl WireDecodeWith<VvcProgramCheck> for PmtSection {
    type Error = Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        check: VvcProgramCheck,
    ) -> Result<Self> {
        Self::decode_wire_with(reader, check)
    }
}

struct Element<'a> {
    stream: &'a PmtStream,
    kind: VvcStreamType,
    start: usize,
    hierarchy: Option<(&'a HierarchyDescriptor, usize)>,
    video: Option<(&'a VvcVideoDescriptor, usize)>,
    parent: Option<usize>,
}

impl<'a> Element<'a> {
    fn read(stream: &'a PmtStream, kind: VvcStreamType, origin: &StreamOrigin) -> Checked<Self> {
        let mut hierarchy = None;
        let mut video = None;
        let mut hrd_management = None;
        let mut timing = None;
        for (i, desc) in stream.descriptors.iter().enumerate() {
            let (start, end) = origin.descriptors.get(i).copied().unwrap_or_default();
            let tag_error = |reason| {
                conflict(
                    TsDescriptor::F.descriptor_tag,
                    desc.descriptor_tag(),
                    BitPos::from_byte(start),
                    reason,
                )
            };
            match desc {
                TsDescriptor::Hierarchy(h) => {
                    if hierarchy.replace((h, end)).is_some() {
                        return Err(tag_error(
                            "ambiguous hierarchy descriptors for one VVC elementary stream",
                        ));
                    }
                }
                TsDescriptor::VvcVideo(v) => {
                    if video.is_some_and(|(previous, _)| previous != v) {
                        return Err(tag_error(
                            "conflicting VVC video descriptors for one elementary stream",
                        ));
                    }
                    video = Some((v, end));
                }
                TsDescriptor::VvcTimingAndHrd(t) => {
                    if hrd_management
                        .replace(t.hrd_management_valid_flag)
                        .is_some_and(|previous| previous != t.hrd_management_valid_flag)
                        || t.picture_and_timing_info.is_some_and(|info| {
                            timing
                                .replace(info)
                                .is_some_and(|previous| !info.equivalent(previous))
                        })
                    {
                        return Err(conflict(
                            TsDescriptor::F.extension_descriptor_tag,
                            extension_descriptor_tag::VVC_TIMING_AND_HRD,
                            BitPos::from_byte(start + 2),
                            "conflicting VVC timing and HRD descriptors for one elementary stream",
                        ));
                    }
                }
                TsDescriptor::Other { .. } => {}
            }
        }
        Ok(Self {
            stream,
            kind,
            start: origin.start,
            hierarchy,
            video,
            parent: None,
        })
    }

    fn declaration(&self) -> Option<VvcTemporalRange> {
        self.video.and_then(|(video, _)| video.temporal_range)
    }

    fn stream_error(&self, reason: &'static str) -> Conflict {
        conflict(
            PmtStream::F.stream_type,
            self.stream.stream_type,
            BitPos::from_byte(self.start),
            reason,
        )
    }

    fn dependency_error(&self, reason: &'static str) -> Conflict {
        let Some((h, end)) = self.hierarchy else {
            return self.stream_error(reason);
        };
        // Table 2-49: the last two octets carry the embedded index and channel.
        conflict(
            HierarchyDescriptor::F.hierarchy_embedded_layer_index,
            h.hierarchy_embedded_layer_index,
            BitPos::new(end.saturating_sub(2) as u32, 2),
            reason,
        )
    }

    fn range_error(&self, minimum: bool) -> Conflict {
        let (video, end) = self.video.expect("checked declaration");
        let range = video.temporal_range.expect("checked range");
        // Table 2-133: the last two octets contain 5 reserved bits and one
        // TemporalId each, independent of the variable sub-profile count.
        let (field, value, offset) = if minimum {
            (
                VvcTemporalRange::F.temporal_id_min,
                range.temporal_id_min(),
                2,
            )
        } else {
            (
                VvcTemporalRange::F.temporal_id_max,
                range.temporal_id_max(),
                1,
            )
        };
        conflict(
            field,
            value,
            BitPos::new(end.saturating_sub(offset) as u32, 5),
            "no contiguous, disjoint VVC temporal partition satisfies the hierarchy",
        )
    }
}

fn resolve<'a>(pmt: &'a PmtSection, origins: &ProgramOrigins) -> Checked<Vec<VvcProgram<'a>>> {
    if !pmt.streams.iter().any(|es| es.vvc_stream_type().is_some()) {
        return Ok(Vec::new());
    }
    for (field, value, byte) in [
        (PmtSection::F.section_number, pmt.section_number, 6),
        (
            PmtSection::F.last_section_number,
            pmt.last_section_number,
            7,
        ),
    ] {
        if value != 0 {
            return Err(conflict(
                field,
                value,
                BitPos::from_byte(origins.section + byte),
                "a complete PMT program definition occupies section zero",
            ));
        }
    }

    let mut pids = BTreeMap::new();
    let mut layers = [None; 1 << HierarchyDescriptor::INDEX_BITS];
    let mut elements = Vec::new();
    let mut bases = Vec::new();
    let untraced = StreamOrigin::default();
    for (index, stream) in pmt.streams.iter().enumerate() {
        let origin = origins.streams.get(index).unwrap_or(&untraced);
        let kind = stream.vvc_stream_type();
        let previous_vvc = pids.insert(stream.elementary_pid, kind.is_some());
        if kind.is_some() || previous_vvc == Some(true) {
            check_pid(stream.elementary_pid, previous_vvc.is_some()).map_err(|error| Conflict {
                field: PmtStream::F.elementary_pid,
                start: BitPos::new(origin.start as u32 + 1, 3),
                error,
            })?;
        }
        let Some(kind) = kind else { continue };
        let es = Element::read(stream, kind, origin)?;
        if let Some((h, _)) = es.hierarchy {
            // Both raw decoding and the PMT writer preflight the six-bit
            // index and its uniqueness across all codecs in this program.
            layers[usize::from(h.hierarchy_layer_index)] = Some(elements.len());
        }
        if kind == VvcStreamType::VideoOrTemporalSubBitstream {
            bases.push(elements.len());
        }
        elements.push(es);
    }

    let implicit_pair = bases.len() == 1 && elements.len() == 2;
    for es in &mut elements {
        if es.kind != VvcStreamType::TemporalSubset {
            continue;
        }
        es.parent = Some(match es.hierarchy {
            Some((h, _)) => {
                layers[usize::from(h.hierarchy_embedded_layer_index)].ok_or_else(|| {
                    es.dependency_error(
                        "VVC hierarchy does not reference a VVC elementary stream in this program",
                    )
                })?
            }
            None if implicit_pair => bases[0],
            None => {
                return Err(es.stream_error("a temporal subset needs an unambiguous VVC hierarchy"));
            }
        });
    }

    let mut groups = vec![Vec::new(); elements.len()];
    for (index, es) in elements.iter().enumerate() {
        let mut root = index;
        let mut visited = 0u64;
        while let Some(parent) = elements[root].parent {
            if let Some((h, _)) = elements[root].hierarchy {
                let bit = 1u64 << h.hierarchy_layer_index;
                if visited & bit != 0 {
                    return Err(elements[root].dependency_error("cyclic VVC temporal hierarchy"));
                }
                visited |= bit;
            }
            root = parent;
        }
        if groups[root].len() == LAYER_COUNT {
            return Err(es.stream_error("more VVC elementary streams than temporal sublayers"));
        }
        groups[root].push(index);
    }
    bases
        .into_iter()
        .map(|base| program(&elements, &groups[base]))
        .collect()
}

// With at most seven TemporalIds, all dependency-respecting partitions
// fit in a small bounded search. In particular, two siblings may both
// depend on the base. Neither PMT position nor hierarchy index orders them.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct Constraint {
    predecessor: u8,
    min: Option<u8>,
    max: Option<u8>,
    observed: u8,
    // A representation contains every TemporalId through this ES's
    // highest one. An incompatible AU bounds that highest ID strictly.
    before: Option<u8>,
}

fn domains(constraints: &[Constraint]) -> Option<[u8; LAYER_COUNT]> {
    fn visit(
        constraints: &[Constraint],
        remaining: u8,
        first: u8,
        masks: &mut [u8; LAYER_COUNT],
    ) -> bool {
        if remaining == 0 {
            return true;
        }
        let mut feasible = false;
        // Reserve at least one TemporalId per unassigned elementary stream.
        let upper = LAYER_COUNT as u8 - remaining.count_ones() as u8;
        for (i, rule) in constraints.iter().enumerate() {
            let bit = 1u8 << i;
            if remaining & bit == 0
                || remaining & rule.predecessor != 0
                || rule.min.is_some_and(|min| min != first)
            {
                continue;
            }
            for last in first..=upper {
                if rule.before.is_some_and(|bound| last >= bound) {
                    break;
                }
                if rule.max.is_some_and(|max| max != last) {
                    continue;
                }
                let interval = (1u8 << (last + 1)) - (1u8 << first);
                if rule.observed & !interval == 0
                    && visit(constraints, remaining ^ bit, last + 1, masks)
                {
                    masks[i] |= interval;
                    feasible = true;
                }
            }
        }
        feasible
    }
    let mut masks = [0; LAYER_COUNT];
    let remaining = (1u8 << constraints.len()) - 1;
    visit(constraints, remaining, 0, &mut masks).then_some(masks)
}

fn program<'a>(elements: &[Element<'a>], group: &[usize]) -> Checked<VvcProgram<'a>> {
    let mut rules = [Constraint::default(); LAYER_COUNT];
    let rules = &mut rules[..group.len()];
    let mut declarations = Vec::new();
    for (i, &index) in group.iter().enumerate() {
        let es = &elements[index];
        if let Some(parent) = es.parent {
            let slot = group
                .iter()
                .position(|&v| v == parent)
                .expect("same dependency root");
            rules[i].predecessor = 1 << slot;
        }
        if let Some(range) = es.declaration() {
            declarations.push((i, range));
            rules[i].min = Some(range.temporal_id_min());
            rules[i].max = Some(range.temporal_id_max());
        } else if group.len() > 1
            && let Some((_, end)) = es.video
        {
            // With no bounds present, Table 2-133 ends in the picture flags
            // and the properties byte. Standalone video can omit the flag.
            return Err(conflict(
                VvcVideoDescriptor::F.temporal_layer_subset_flag,
                0,
                BitPos::from_byte(end.saturating_sub(2)),
                "a VVC temporal sub-bitstream descriptor must signal its temporal bounds",
            ));
        }
    }
    let Some(masks) = domains(rules) else {
        // Diagnose the first impossible field in temporal order, including
        // cases with an undeclared range between two explicit declarations.
        for rule in &mut *rules {
            rule.min = None;
            rule.max = None;
        }
        declarations.sort_by_key(|(_, range)| range.temporal_id_min());
        for (i, range) in declarations {
            rules[i].min = Some(range.temporal_id_min());
            if domains(rules).is_none() {
                return Err(elements[group[i]].range_error(true));
            }
            rules[i].max = Some(range.temporal_id_max());
            if domains(rules).is_none() {
                return Err(elements[group[i]].range_error(false));
            }
        }
        unreachable!("an acyclic group of at most seven streams admits a partition without bounds")
    };
    let mut ordered = Vec::with_capacity(group.len());
    for (i, &index) in group.iter().enumerate() {
        let es = &elements[index];
        ordered.push(VvcProgramElement {
            stream: es.stream,
            temporal_range: es.declaration(),
            predecessor: es.parent.map(|index| elements[index].stream.elementary_pid),
            possible: masks[i],
        });
    }
    ordered.sort_by_key(|es| es.possible.trailing_zeros());
    Ok(VvcProgram { elements: ordered })
}

/// Joint temporal assignment for one VVC video. The same TemporalId cannot
/// occur on two PIDs, and observations must admit a contiguous assignment
/// even when none of the individual descriptors signalled temporal bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcTemporalObservations {
    pids: [Pid; LAYER_COUNT],
    rules: [Constraint; LAYER_COUNT],
    initial: [u8; LAYER_COUNT],
    possible: [u8; LAYER_COUNT],
    count: usize,
}

enum Observation {
    OnPid,
    AboveRepresentation,
}

impl VvcTemporalObservations {
    /// Validate one complete access unit and commit only on success. At most
    /// seven first sightings can narrow the domains between resets.
    pub fn observe(&mut self, pid: Pid, tid: u8) -> Result<()> {
        self.refine(pid, tid, Observation::OnPid)
    }

    /// An AU incompatible with this ES's highest temporal sublayer
    /// representation (§2.1.162) must lie strictly above it. With implicit
    /// bounds, narrow the legal assignments without guessing sibling order.
    /// A contradiction leaves all earlier observations unchanged.
    pub fn exclude_from_representation(&mut self, pid: Pid, tid: u8) -> Result<()> {
        self.refine(pid, tid, Observation::AboveRepresentation)
    }

    fn refine(&mut self, pid: Pid, tid: u8, observation: Observation) -> Result<()> {
        let Some(i) = self.pids[..self.count].iter().position(|&p| p == pid) else {
            return Err(invalid(
                PmtStream::F.elementary_pid,
                pid.get(),
                "PID does not belong to this VVC video",
            ));
        };
        let conflict = || Error::InvalidVvcProgram {
            field: "TemporalId",
            value: u64::from(tid),
            reason: "access unit conflicts with the VVC program or earlier temporal assignments",
        };
        if usize::from(tid) >= LAYER_COUNT {
            return Err(conflict());
        }
        let mut candidate = self.rules;
        match observation {
            Observation::OnPid => {
                if self.possible[i] & (1 << tid) == 0 {
                    return Err(conflict());
                }
                if self.rules[i].observed & (1 << tid) != 0 {
                    return Ok(());
                }
                candidate[i].observed |= 1 << tid;
            }
            Observation::AboveRepresentation => {
                if self.possible[i] >> tid == 0 {
                    return Ok(());
                }
                candidate[i].before = Some(tid);
            }
        }
        let possible = domains(&candidate[..self.count]).ok_or_else(conflict)?;
        self.rules = candidate;
        self.possible = possible;
        Ok(())
    }

    /// Forget AU observations while retaining this program's exact PMT declarations.
    pub fn reset(&mut self) {
        for rule in &mut self.rules[..self.count] {
            rule.observed = 0;
            rule.before = None;
        }
        self.possible = self.initial;
    }
}
