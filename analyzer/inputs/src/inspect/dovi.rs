//! Project a record's already indexed dependencies onto the current tree.
//! Node IDs belong to one expansion only. Syntax and CRC validation stay in
//! the codec, while context is keyed by the verified source unit.
use crate::{
    AnalysisSession, ByteBacking, FieldDependencies, FieldDependency, FieldOrigin, FrameId,
    InspectView, MediaFrame,
    index::SessionIndex,
    ingest::{
        presentation::{
            Av1, Producers,
            dovi::{History, Sources},
        },
        projected_units,
    },
};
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
}

struct Group<'a> {
    root: &'a SyntaxNode,
    fields: &'a [SyntaxNode],
}

impl Group<'_> {
    fn damaged(&self) -> bool {
        self.root.status != NodeStatus::Ok
            || self.fields.iter().any(|node| node.status != NodeStatus::Ok)
    }
    fn checked(&self) -> bool {
        !self.damaged()
            && self
                .fields
                .iter()
                .any(|n| n.desc == Vdr::F.rpu_data_crc32.descriptor())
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
        Some(Group {
            root,
            fields: &children[..end],
        })
    })
}

pub fn dolby_vision_metadata(view: &InspectView) -> Option<DolbyVisionMetadata> {
    let mut coverage = None;
    for group in groups(view) {
        let counts = coverage.get_or_insert_with(DolbyVisionMetadata::default);
        if group.damaged() {
            counts.damaged += 1;
        } else if !group.checked() || group.fields.iter().any(SyntaxNode::is_opaque) {
            counts.partial += 1;
        } else {
            counts.readable += 1;
        }
    }
    coverage
}
pub(super) fn dependencies(
    index: &SessionIndex,
    session: &AnalysisSession,
    view: &InspectView,
    frame: Option<FrameId>,
) -> FieldDependencies {
    let mut out = FieldDependencies::new();
    let mut groups = groups(view).filter(Group::checked).peekable();
    if groups.peek().is_none() {
        return out;
    }
    let inputs = frame
        .and_then(|id| session.frame(id))
        .and_then(|record| Inputs::new(index, session, view, record));
    for group in groups {
        let sources = inputs
            .as_ref()
            .map(|i| i.sources(group.root))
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

fn resolve(out: &mut FieldDependencies, fields: &[SyntaxNode], sources: Sources) {
    let mut dynamic = false;
    let mut affected = None;
    for node in fields {
        let descriptor = node.desc;
        if descriptor == VdrHeader::F.vdr_seq_info_present_flag.descriptor()
            && node.value == SyntaxValue::Bool(false)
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
    Projected(Sources),
    Contiguous {
        history: &'a History,
        frame: FrameId,
        start: usize,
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
            let analyzer = index.analyzers.video(crate::codecs::AV1_ID)?;
            let av1 = (analyzer as &dyn std::any::Any).downcast_ref::<Producers<Av1>>()?;
            (av1.rpus(frame.track_id)?, crate::targets::AV1_OBU)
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
            return Some(Self::Projected(history.at(frame.id, unit.before)));
        }
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return None;
        };
        let mut units: Vec<_> = frame
            .sub_units
            .iter()
            .filter_map(|&id| session.sub_unit(id))
            .filter(|u| {
                u.frame_id == frame.id
                    && u.inspect_target == target
                    && (if view.target == target {
                        u.byte_range == *layer_range
                    } else {
                        layer_range.start <= u.byte_range.start
                            && u.byte_range.end <= layer_range.end
                    })
            })
            .collect();
        units.sort_unstable_by_key(|u| u.byte_range.start);
        Some(Self::Contiguous {
            history,
            frame: frame.id,
            start: layer_range.start,
            units,
        })
    }
    fn sources(&self, node: &SyntaxNode) -> Sources {
        match self {
            Self::Projected(sources) => *sources,
            Self::Contiguous {
                history,
                frame,
                start,
                units,
            } => {
                let bytes = node.span.byte_range();
                let Some(first) = start.checked_add(bytes.start) else {
                    return Sources::default();
                };
                let Some(last) = start.checked_add(bytes.end) else {
                    return Sources::default();
                };
                let prior = &units[..units.partition_point(|u| u.byte_range.start <= first)];
                prior
                    .last()
                    .filter(|u| last <= u.byte_range.end)
                    .map(|u| history.at(*frame, u.byte_range.start))
                    .unwrap_or_default()
            }
        }
    }
}
