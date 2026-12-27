//! Project a record's already indexed dependencies onto the current tree.
//! Node IDs belong to one expansion only. Syntax and CRC validation stay in
//! the codec, while context is keyed by the verified source unit.
use crate::{
    AnalysisSession, ByteBacking, FieldDependencies, FieldDependency, FieldOrigin, FrameId,
    InspectView, MediaFrame,
    index::SessionIndex,
    ingest::{
        presentation::dovi::{History, Sources},
        projected_units,
    },
};
use codec_av1::metadata::Av1Metadata;
use codec_video_metadata::Dolby;
use codec_video_metadata::dovi::{
    Emdf, Sequence, Vdr, VdrHeader,
    display::{Compression, Metadata},
    mapping::Reference,
};
use wire_codec::{NodeStatus, SyntaxNode, SyntaxValue};

/// Syntax coverage for the RPUs actually visible in this tree. Resolution
/// of earlier declarations and pixel processing are independent facts.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct DolbyVisionMetadata {
    pub readable: usize,
    pub partial: usize,
    pub damaged: usize,
    /// The syntax output ended before the RPU's trailer was displayed.
    pub budget_limited: usize,
}

struct Group<'a> {
    root: &'a SyntaxNode,
    fields: &'a [SyntaxNode],
    status: Status,
}

#[derive(Clone, Copy)]
enum Status {
    Damaged,
    BudgetLimited,
    Partial,
    Readable,
}

fn status(view: &InspectView, root: &SyntaxNode, fields: &[SyntaxNode]) -> Status {
    // The AV1 stop bit and EMDF footer follow the RPU. Validate only the
    // enclosing metadata, never inherit a failure from another OBU.
    let mut ancestors = std::iter::successors(Some(root), |node| view.tree.get(node.parent?))
        .take(usize::from(root.depth) + 1);
    if root.status != NodeStatus::Ok
        || fields.iter().any(|n| n.status != NodeStatus::Ok)
        || ancestors.any(|n| {
            n.status != NodeStatus::Ok
                && (n.desc == Dolby::F.dolby_vision.descriptor()
                    || n.desc == Av1Metadata::SCHEMA.root.descriptor())
        })
    {
        return Status::Damaged;
    }
    if fields.iter().any(SyntaxNode::is_opaque) {
        return Status::Partial;
    }
    if fields
        .iter()
        .any(|n| n.desc == Vdr::F.rpu_data_crc32.descriptor())
    {
        Status::Readable
    } else if view.tree.output_budget_exhausted {
        Status::BudgetLimited
    } else {
        Status::Partial
    }
}

fn groups(view: &InspectView) -> impl Iterator<Item = Group<'_>> {
    let nodes = &view.tree.nodes;
    nodes.iter().enumerate().filter_map(move |(index, root)| {
        if root.desc != Emdf::F.rpu.descriptor() {
            return None;
        }
        let children = &nodes[index + 1..];
        let end = children
            .iter()
            .position(|n| n.depth <= root.depth)
            .unwrap_or(children.len());
        let fields = &children[..end];
        Some(Group {
            root,
            fields,
            status: status(view, root, fields),
        })
    })
}

pub fn dolby_vision_metadata(view: &InspectView) -> Option<DolbyVisionMetadata> {
    let mut coverage = None;
    for group in groups(view) {
        let counts = coverage.get_or_insert_with(DolbyVisionMetadata::default);
        match group.status {
            Status::Damaged => counts.damaged += 1,
            Status::Partial => counts.partial += 1,
            Status::Readable => counts.readable += 1,
            Status::BudgetLimited => counts.budget_limited += 1,
        }
    }
    coverage
}
pub(super) fn dependencies(
    index: &SessionIndex,
    session: &AnalysisSession,
    view: &InspectView,
) -> FieldDependencies {
    let mut out = FieldDependencies::new();
    // A single mdat or transport tree can contain many expanded samples.
    // Build the unit lookup once per owner, including negative lookups.
    let mut cached = None;
    for group in groups(view) {
        if matches!(group.status, Status::Damaged) {
            continue;
        }
        let key = view.field_frame(session, group.root.id);
        if cached.as_ref().is_none_or(|(id, _)| *id != key) {
            let inputs = key
                .and_then(|id| session.frame(id))
                .and_then(|record| Inputs::new(index, session, view, record));
            cached = Some((key, inputs));
        }
        let sources = cached
            .as_ref()
            .and_then(|(_, inputs)| inputs.as_ref())
            .map(|i| i.sources(session, view, group.root))
            .unwrap_or_default();
        resolve(&mut out, group.fields, sources);
    }
    out
}

fn dependency(origin: Option<FieldOrigin>) -> FieldDependency {
    origin.map_or(FieldDependency::Missing, |origin| {
        FieldDependency::Resolved { origin }
    })
}

// The tree may end immediately after the presence flag. Only use
// fields that precede it, never the absence of a later opaque branch.
fn processing_header(fields: &[SyntaxNode]) -> Option<bool> {
    let value = |field: wire_codec::FieldSpec| {
        let node = fields.iter().find(|n| n.desc == field.descriptor())?;
        let SyntaxValue::UInt(value) = node.value else {
            return None;
        };
        Some(value)
    };
    let f = VdrHeader::F;
    Some(VdrHeader::supports_processing(
        value(f.rpu_format)?.try_into().ok()?,
        value(f.vdr_rpu_profile)?.try_into().ok()?,
        value(f.vdr_rpu_level)?.try_into().ok()?,
    ))
}

fn resolve(out: &mut FieldDependencies, fields: &[SyntaxNode], sources: Sources) {
    let mut dynamic = false;
    let mut affected = None;
    for node in fields {
        let descriptor = node.desc;
        if descriptor == VdrHeader::F.vdr_seq_info_present_flag.descriptor()
            && node.value == SyntaxValue::Bool(false)
            && processing_header(fields) == Some(true)
        {
            out.insert(node.id, FieldDependency::Missing);
        }
        let SyntaxValue::UInt(value) = node.value else {
            continue;
        };
        if descriptor == Reference::F.prev_vdr_rpu_id.descriptor() {
            let origin = sources
                .mapping
                .filter(|(id, _)| u64::from(id.get()) == value)
                .map(|(_, origin)| origin);
            out.insert(node.id, dependency(origin));
        } else if descriptor == Sequence::F.dm_compression.descriptor() {
            dynamic = value == u64::from(u8::from(Compression::DynamicOnly));
        } else if descriptor == Metadata::F.affected_dm_metadata_id.descriptor() {
            affected = Some(value);
            if dynamic {
                let origin = sources
                    .signal
                    .filter(|(id, _)| u64::from(id.get()) == value)
                    .map(|(_, origin)| origin);
                out.insert(node.id, dependency(origin));
            }
        } else if descriptor == Metadata::F.current_dm_metadata_id.descriptor()
            && affected != Some(value)
        {
            let origin = sources
                .current
                .filter(|(id, _)| u64::from(id.get()) == value)
                .map(|(_, origin)| origin);
            out.insert(node.id, dependency(origin));
        }
    }
}

enum Inputs<'a> {
    Single(Sources),
    Contiguous {
        history: &'a History,
        frame: FrameId,
        units: Vec<&'a crate::SubUnit>,
    },
}

impl<'a> Inputs<'a> {
    fn new(
        index: &'a SessionIndex,
        session: &'a AnalysisSession,
        view: &InspectView,
        frame: &MediaFrame,
    ) -> Option<Self> {
        let (history, target) = if frame.codec == crate::codecs::HEVC {
            (
                index.video(frame.codec.id()?)?.rpus(frame.track_id)?,
                crate::targets::HEVC_NALU,
            )
        } else if frame.codec == crate::codecs::AV1 {
            (index.av1()?.rpus(frame.track_id)?, crate::targets::AV1_OBU)
        } else {
            return None;
        };
        if let Some(projection) = projected_units(session, frame) {
            let units = projection.ok()?;
            let mut matching = units.iter().filter(|u| {
                u.target == target && view.target == target && u.backing == view.backing
            });
            let unit = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            return Some(Self::Single(history.at(frame.id, unit.before)));
        }
        let units = frame
            .sub_units
            .iter()
            .filter_map(|&id| session.sub_unit(id))
            .filter(|u| u.frame_id == frame.id && u.inspect_target == target);
        if view.target == target {
            let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
                return None;
            };
            let mut matching = units.filter(|u| u.byte_range == *layer_range);
            let unit = matching.next()?;
            return matching
                .next()
                .is_none()
                .then(|| Self::Single(history.at(frame.id, unit.byte_range.start)));
        }
        let mut units: Vec<_> = units.collect();
        units.sort_unstable_by_key(|u| u.byte_range.start);
        Some(Self::Contiguous {
            history,
            frame: frame.id,
            units,
        })
    }
    fn sources(&self, session: &AnalysisSession, view: &InspectView, node: &SyntaxNode) -> Sources {
        match self {
            Self::Single(sources) => *sources,
            Self::Contiguous {
                history,
                frame,
                units,
            } => {
                let Some(bytes) = view.media_occurrence(session, *frame, node.id) else {
                    return Sources::default();
                };
                let prior = &units[..units.partition_point(|u| u.byte_range.start <= bytes.start)];
                prior
                    .last()
                    .filter(|u| bytes.end <= u.byte_range.end)
                    .map(|u| history.at(*frame, u.byte_range.start))
                    .unwrap_or_default()
            }
        }
    }
}
