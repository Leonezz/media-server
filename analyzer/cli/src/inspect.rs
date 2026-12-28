//! Translate CLI coordinates into the same lineage and unit pages used by
//! the workbench. A layer can have many siblings and several local trees.
#[cfg(feature = "deep-analysis")]
mod deep;
mod tree;

use std::str::FromStr;

use analyzer_core::{
    AnalysisEntity, AnalysisSession, ByteBacking, DiagnosticId, EntityAnchor, Expansion, FrameId,
    InspectView, LayerRole, LineageNode, PacketId, PayloadKind, SignalingId, TrackId, TransportId,
    WireDirection, inspect_lineage_node,
    presentation::{DisplayEventId, PictureId},
};
use clap::{Args, ValueEnum};
use serde_json::json;
use wire_codec::{BitPos, SyntaxTree, SyntaxValue};

use crate::{
    ProbeError,
    output::Report,
    selection::{self, Clock, Time},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    All,
    Index(usize),
    Named(LayerRole),
}

impl FromStr for Layer {
    type Err = &'static str;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(match text {
            "all" => Self::All,
            "container" => Self::Named(LayerRole::Container),
            "transport" => Self::Named(LayerRole::Transport),
            "frame" => Self::Named(LayerRole::Frame),
            "config" => Self::Named(LayerRole::CodecConfig),
            "unit" => Self::Named(LayerRole::CodecUnit),
            "signaling" => Self::Named(LayerRole::Signaling),
            _ => Self::Index(text.parse().map_err(|_| "expected a layer index or all, container, transport, frame, config, unit, signaling")?),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum Domain {
    #[default]
    Media,
    Rx,
    Tx,
    Local,
}

/// A physical unit can trigger several displays. Keep the requested entity
/// alongside its byte anchor when rendering the classic text report.
#[derive(Clone, Copy)]
pub(super) enum Focus {
    SubUnit(usize),
    Presentation(AnalysisEntity),
}

#[derive(Args, Default)]
pub struct Request {
    /// Global record ID (defaults to 0).
    #[arg(long, visible_alias = "frame", group = "anchor")]
    pub record: Option<u32>,
    /// Inspect a container packet, including a standalone MP4 box.
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub packet: Option<u32>,
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub signaling: Option<u32>,
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub transport: Option<u32>,
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub issue: Option<u32>,
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub picture: Option<u32>,
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub display: Option<u32>,
    /// Track configuration, or the track to search for --time.
    #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
    pub track: Option<u32>,
    /// Nearest timed record, e.g. 5.87s. Specify --track for multiple tracks.
    #[arg(long, conflicts_with_all=["packet","signaling","record","transport","issue","picture","display"], allow_hyphen_values=true)]
    pub time: Option<Time>,
    #[arg(long, value_enum, requires = "time")]
    pub clock: Option<Clock>,
    /// Outermost index is 0. Named layers include every sibling.
    #[arg(
        long,
        value_name = "INDEX|all|container|transport|frame|config|unit|signaling"
    )]
    pub layer: Option<Layer>,
    /// Unit index inside the selected record.
    #[arg(long)]
    pub sub_unit: Option<usize>,
    /// Expand an omitted table entry or range. Repeat to combine requests.
    #[arg(long, value_name = "PATH")]
    pub expand: Vec<String>,
    /// Relative byte within one layer (decimal or hex).
    #[arg(long, conflicts_with="offset", value_parser=selection::parse_offset)]
    pub byte: Option<usize>,
    /// Source offset. With no selector, locate its indexed owner automatically.
    #[arg(long, value_parser=selection::parse_offset)]
    pub offset: Option<usize>,
    #[arg(long, value_enum, requires = "offset")]
    pub domain: Option<Domain>,
    /// Within-byte bit in the reader's bit order (0..7).
    #[arg(long, value_parser=clap::value_parser!(u8).range(0..=7))]
    pub bit: Option<u8>,
    /// Match a complete field path or suffix and return its subtree.
    #[arg(long)]
    pub path: Option<String>,
    /// Read contextual syntax. An indexed --path can load a folded arithmetic group.
    #[arg(long)]
    pub deep: bool,
    /// Include field definitions, code-table matches and versioned sources for this page.
    #[arg(long)]
    pub explain: bool,
    /// Maximum depth below the selected field or tree root.
    #[arg(long)]
    pub depth: Option<u16>,
    /// Rows per structured response (default 1000).
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=10_000))]
    pub limit: Option<u32>,
    #[arg(long)]
    pub cursor: Option<usize>,
}

impl Request {
    pub fn validate(&self) -> Result<(), ProbeError> {
        if self.deep && !cfg!(feature = "deep-analysis") {
            return Err(ProbeError::Unavailable(
                "deep syntax is not built, enable the deep-analysis feature",
            ));
        }
        if self.bit.is_some() && self.byte.is_none() && self.offset.is_none() {
            return Err(ProbeError::Usage("--bit requires --byte or --offset"));
        }
        if self
            .path
            .as_ref()
            .is_some_and(|p| p.is_empty() || p.len() > 4096)
            || self.expand.len() > 64
            || self.expand.iter().any(|p| p.is_empty() || p.len() > 4096)
        {
            return Err(ProbeError::Usage(
                "expected a nonempty path up to 4096 bytes and at most 64 expansions",
            ));
        }
        if self.layer == Some(Layer::All)
            && (self.byte.is_some() || self.domain == Some(Domain::Local))
        {
            return Err(ProbeError::Usage(
                "a local byte requires one layer, use --offset for all layers",
            ));
        }
        Ok(())
    }

    pub fn classic(&self) -> bool {
        matches!(self.layer, None | Some(Layer::Index(_)))
            && !self.deep
            && !self.explain
            && self.path.is_none()
            && self.offset.is_none()
            && self.bit.is_none()
            && self.depth.is_none()
            && self.limit.is_none()
            && self.cursor.is_none()
    }

    pub fn layer_index(&self) -> Option<usize> {
        match self.layer {
            Some(Layer::Index(i)) => Some(i),
            _ => None,
        }
    }

    pub(super) fn focus(&self) -> Option<Focus> {
        if let Some(id) = self.picture {
            Some(Focus::Presentation(AnalysisEntity::Picture(PictureId(id))))
        } else if let Some(id) = self.display {
            Some(Focus::Presentation(AnalysisEntity::Display(
                DisplayEventId(id),
            )))
        } else {
            self.sub_unit.map(Focus::SubUnit)
        }
    }

    pub fn anchor(&self, s: &AnalysisSession) -> Result<EntityAnchor, ProbeError> {
        let missing = ProbeError::Usage("selection is outside the indexed input");
        let a = if let Some(time) = self.time {
            EntityAnchor::Frame(
                selection::at_time(s, self.track, time, self.clock.unwrap_or_default())?.id,
            )
        } else if let Some(id) = self.record {
            EntityAnchor::Frame(FrameId(id))
        } else if let Some(id) = self.packet {
            EntityAnchor::Packet(PacketId(id))
        } else if let Some(id) = self.signaling {
            EntityAnchor::Signaling(SignalingId(id))
        } else if let Some(id) = self.track {
            EntityAnchor::TrackConfig(TrackId(id))
        } else if let Some(id) = self.issue {
            EntityAnchor::Issue(DiagnosticId(id))
        } else if let Some(id) = self.transport {
            EntityAnchor::Transport(TransportId(id))
        } else if let Some(Focus::Presentation(entity)) = self.focus() {
            s.entity_anchor(entity).ok_or(missing)?
        } else if let Some(byte) = self.offset {
            match self.domain.unwrap_or_default() {
                Domain::Media => s.media_byte_anchor(byte).ok_or(missing)?,
                Domain::Local => EntityAnchor::Frame(FrameId(0)),
                domain => {
                    let (id, _) = s.wire_record_at(direction(domain), byte).ok_or(missing)?;
                    EntityAnchor::Transport(id)
                }
            }
        } else {
            EntityAnchor::Frame(FrameId(0))
        };
        Ok(a)
    }

    fn local(&self, s: &AnalysisSession, node: &LineageNode) -> Option<usize> {
        if let Some(byte) = self.byte {
            return Some(byte);
        }
        let byte = self.offset?;
        match self.domain.unwrap_or_default() {
            Domain::Media => node.backing.local_byte(byte),
            Domain::Local => Some(byte),
            domain => {
                let ByteBacking::Transport { transport_id, .. } = &node.backing else {
                    return None;
                };
                let (id, local) = s.wire_record_at(direction(domain), byte)?;
                (id == *transport_id).then_some(local)
            }
        }
    }

    pub fn inspect(&self, s: &AnalysisSession) -> Result<Report, ProbeError> {
        self.read(s, false)
    }

    /// A conditional field can be present on just one side of a comparison.
    pub(crate) fn compare_fields(&self, s: &AnalysisSession) -> Result<Report, ProbeError> {
        self.read(s, true)
    }

    fn read(&self, s: &AnalysisSession, allow_absent_path: bool) -> Result<Report, ProbeError> {
        self.validate()?;
        let mut anchor = self.anchor(s)?;
        if let Some(i) = self.sub_unit {
            let EntityAnchor::Frame(id) = anchor else {
                return Err(ProbeError::Usage("--sub-unit requires a record"));
            };
            anchor = EntityAnchor::SubUnit(
                *s.frame(id)
                    .and_then(|f| f.sub_units.get(i))
                    .ok_or(ProbeError::Usage("record or sub-unit does not exist"))?,
            );
        }
        let stack = s.resolve_lineage(anchor);
        if stack.slots.is_empty() {
            return Err(ProbeError::Usage(
                "no such indexed selection or syntax layer",
            ));
        }
        let selected = self.layer.unwrap_or_else(|| {
            let slot = if self.offset.is_some() && self.domain != Some(Domain::Local) {
                stack
                    .slots
                    .iter()
                    .rposition(|slot| slot.siblings.iter().any(|n| self.local(s, n).is_some()))
            } else {
                None
            };
            Layer::Index(slot.unwrap_or(stack.active_slot))
        });
        let mut output = tree::Output::new(self, s, anchor);
        #[cfg(feature = "deep-analysis")]
        let mut pages = deep::Pages::default();
        let mut expanded = vec![false; self.expand.len()];
        let mut count = 0;
        'layers: for (index, slot) in stack.slots.iter().enumerate() {
            for (sibling, node) in slot.siblings.iter().enumerate() {
                let local = self.local(s, node);
                if self.offset.is_some() && local.is_none() {
                    continue;
                }
                let active = self.offset.is_some() && self.domain != Some(Domain::Local)
                    || sibling == slot.active_idx;
                let accept = match selected {
                    Layer::All => true,
                    Layer::Index(i) => i == index && active,
                    Layer::Named(role) => {
                        node.role == role
                            || role == LayerRole::CodecUnit
                                && node.role == LayerRole::Frame
                                && node.sub_unit_id.is_some()
                    }
                };
                if !accept
                    || matches!(anchor,EntityAnchor::SubUnit(id) if node.sub_unit_id.is_some_and(|n|n!=id))
                {
                    continue;
                }
                if count == 128 {
                    output
                        .report
                        .partial(json!({"code":"layer_budget_exceeded","limit":count}));
                    break 'layers;
                }
                count += 1;
                let mut view = inspect_lineage_node(s, node)?;
                let focus = if let Some(byte) = local {
                    let pos = BitPos::new(
                        u32::try_from(byte)
                            .map_err(|_| ProbeError::Usage("byte offset too large"))?,
                        self.bit.unwrap_or(0),
                    );
                    if byte >= view.raw_bytes.len() {
                        return Err(ProbeError::Usage("byte outside the selected layer"));
                    }
                    view.expand(s, Expansion::Byte(byte))?;
                    Some(pos)
                } else {
                    None
                };
                for (path, done) in self.expand.iter().zip(&mut expanded) {
                    let request = Expansion::Path(path);
                    if matches!(selected, Layer::Index(_))
                        || view.can_expand(request)
                        || view.tree.find_by_path(path).is_some()
                    {
                        view.expand(s, request)?;
                        *done = true;
                    }
                }
                #[cfg(feature = "deep-analysis")]
                if self.deep {
                    deep::load(&mut pages, s, anchor, node, &mut view, focus, &mut output)?;
                }
                output.layer(index, sibling, node, &view, focus)?;
            }
        }
        if count == 0 {
            return Err(ProbeError::Usage(
                "no layer matches the selection and coordinates",
            ));
        }
        if expanded.contains(&false) {
            return Err(ProbeError::Usage(
                "no selected layer contains the requested expansion",
            ));
        }
        output.finish(allow_absent_path)
    }
}

fn direction(domain: Domain) -> WireDirection {
    if domain == Domain::Rx {
        WireDirection::Rx
    } else {
        WireDirection::Tx
    }
}

/// Text protocol values and diagnostics can contain private request data.
/// Keep field names, structural metadata and numeric values in text reports.
pub(super) fn protect_text(view: &mut InspectView) {
    fn redact(tree: &mut SyntaxTree) {
        for node in &mut tree.nodes {
            if matches!(node.value, SyntaxValue::Text(_)) {
                node.value = SyntaxValue::Text("[redacted]".into());
            }
            node.meaning = None;
        }
        for diag in &mut tree.diagnostics {
            if !diag.is_budget_notice() {
                diag.message = "syntax error".into();
            }
        }
        for attachment in &mut tree.attachments {
            redact(&mut attachment.tree);
        }
    }
    if view.payload_kind == PayloadKind::TextUtf8
        || matches!(
            view.backing,
            ByteBacking::Transport { .. } | ByteBacking::Redacted { .. }
        )
    {
        redact(&mut view.tree);
        view.label = view.profile.badge.to_owned();
        use analyzer_core::InspectMessage;
        if let Some(issue) = &mut view.error_message {
            *issue = match issue {
                InspectMessage::Invalid(_) => {
                    InspectMessage::Invalid("invalid or truncated input".into())
                }
                InspectMessage::Unsupported { cause, .. } => InspectMessage::Unsupported {
                    summary: "unsupported configuration".into(),
                    cause: yams_diagnostics::Reason::new(cause.code()),
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sdp_text_is_redacted_even_when_reached_from_the_record() {
        let input =
            b"v=0\r\no=- 7 1 IN IP4 127.0.0.1\r\ns=PRIVATE\r\nt=0 0\r\nm=audio 1234 RTP/AVP 0\r\n";
        let session =
            analyzer_inputs::Inputs::from_bytes("example.sdp", input.as_slice().into(), None)
                .unwrap();
        let req = Request {
            layer: Some(Layer::All),
            ..Default::default()
        };
        let report = req.inspect(&session).unwrap();
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("session_name"));
        assert!(!json.contains("PRIVATE"));
        let text = crate::render_inspect_report(
            &session,
            EntityAnchor::Frame(FrameId(0)),
            None,
            None,
            &[],
            None,
        )
        .unwrap();
        assert!(!text.contains("PRIVATE"), "{text}");

        // A direct layer can report an unsupported tool without a unit page.
        // Its stable category is public, its display text and fields are not.
        let anchor = EntityAnchor::Frame(FrameId(0));
        let stack = session.resolve_lineage(anchor);
        let slot = &stack.slots[stack.active_slot];
        let node = &slot.siblings[slot.active_idx];
        let mut view = inspect_lineage_node(&session, node).unwrap();
        // Use the wire reader's actual failed root and diagnostic. Its
        // structural coordinates remain visible after text redaction.
        let root = wire_codec::ScopeSpec::from_static(view.tree.root().unwrap().desc);
        view.tree = wire_codec::InspectTextReader::new_root(root, "PRIVATE")
            .finish(Err::<(), _>("PRIVATE backend name"))
            .tree;
        assert!(!view.tree.diagnostics.is_empty());
        view.error_message = Some(analyzer_core::InspectMessage::Unsupported {
            summary: "PRIVATE".into(),
            cause: yams_diagnostics::reason!("test.tool", name = "PRIVATE"),
        });
        protect_text(&mut view);
        let Some(analyzer_core::InspectMessage::Unsupported { summary, cause }) =
            &view.error_message
        else {
            panic!("redaction changed the error category");
        };
        assert!(!summary.contains("PRIVATE"));
        assert!(cause.fields().is_empty());
        let mut out = tree::Output::new(&req, &session, anchor);
        out.layer(0, 0, node, &view, None).unwrap();
        assert_eq!(
            out.report.diagnostics,
            [serde_json::json!({
                "code":"unsupported_configuration", "layer":0, "cause":"test.tool",
            })]
        );
        assert!(
            !serde_json::to_string(&out.report)
                .unwrap()
                .contains("PRIVATE")
        );
    }
}
