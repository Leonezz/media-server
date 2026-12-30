//! Only paths, typed scalars and coordinates cross the report boundary.
//! Free text, diagnostic messages and media buffers stay in the session.
use analyzer_core::{
    AnalysisSession, ByteBacking, EntityAnchor, EvidenceFields, FieldExplanation, FrameId,
    InspectView, LengthRead, LineageNode,
};
use serde_json::{Value, json};
use wire_codec::{
    BitHit, BitPos, BitSpan, PayloadProgress, Publisher, SyntaxNode, SyntaxTree, SyntaxValue,
    ValueKey,
};

use super::Request;
use crate::{ProbeError, output::Report};

pub(super) struct Output<'a> {
    pub(super) request: &'a Request,
    session: &'a AnalysisSession,
    evidence: Option<EvidenceFields<'a>>,
    pub report: Report,
    rows: Vec<Value>,
    trees: Vec<Value>,
    layers: Vec<Value>,
    matched: usize,
    pub attempted: usize,
}

impl<'a> Output<'a> {
    pub fn new(request: &'a Request, s: &'a AnalysisSession, anchor: EntityAnchor) -> Self {
        let mut selection = json!({"anchor":anchor,"sub_unit":request.sub_unit,"deep":request.deep,
            "offset":request.offset,"byte":request.byte,"bit":request.bit,
            "domain":request.offset.map(|_|format!("{:?}", request.domain.unwrap_or_default()).to_ascii_lowercase()),
            "path":request.path,"depth":request.depth,"limit":request.limit.unwrap_or(1000),
            "cursor":request.cursor.unwrap_or(0)});
        if request.explain {
            selection["explain"] = true.into();
        }
        if let Some(id) = request.picture {
            selection["picture"] = id.into();
        }
        if let Some(id) = request.display {
            selection["display"] = id.into();
            crate::output::display_release(
                &mut selection,
                s,
                analyzer_core::presentation::DisplayEventId(id),
            );
        }
        if let Some(groups) = super::visual_groups(s, anchor, request.focus()) {
            selection["mp4_visual_groups"] = groups;
        }
        Self {
            request,
            session: s,
            evidence: request.explain.then(|| EvidenceFields::new(s, anchor)),
            report: Report::new("inspect", Some(s), selection, Value::Null),
            rows: Vec::new(),
            trees: Vec::new(),
            layers: Vec::new(),
            matched: 0,
            attempted: 0,
        }
    }

    pub fn layer(
        &mut self,
        index: usize,
        sibling: usize,
        node: &LineageNode,
        view: &InspectView,
        focus: Option<BitPos>,
    ) -> Result<(), ProbeError> {
        if let (Some(fields), Some(record)) = (&mut self.evidence, node.frame_id) {
            fields.observe(record, view);
        }
        let layer = self.layers.len();
        let (backing, base) = match &view.backing {
            ByteBacking::StreamSlice {
                layer_range,
                outer_range,
            } => (
                json!({"domain":"media","range":layer_range,"outer_range":outer_range}),
                Some(layer_range.start),
            ),
            ByteBacking::Reassembled { source_ranges, .. } => (
                json!({"domain":"reassembled","source_ranges":source_ranges}),
                None,
            ),
            ByteBacking::Transport { transport_id, .. } => {
                (json!({"domain":"transport","transport":transport_id}), None)
            }
            ByteBacking::Decoded { .. } => (json!({"domain":"decoded"}), None),
            ByteBacking::Redacted { .. } => (json!({"domain":"redacted"}), None),
        };
        let mut meta = json!({"id":layer,"index":index,"sibling":sibling,"role":node.role,
            "record":node.frame_id,"packet":node.packet_id,"unit_id":node.sub_unit_id,
            "target":view.target,"length":view.raw_bytes.len(),"backing":backing,
            "contextual":view.has_unit_pages()});
        if let Some(pos) = focus {
            let (hit, escape) = match view.tree.node_at_bit(pos) {
                BitHit::Node(id) => (Some(id), false),
                BitHit::EmulationPreventionByte { enclosing_node, .. } => (enclosing_node, true),
                BitHit::None => (None, false),
            };
            meta["hit"] = json!({"byte":pos.byte,"bit":pos.bit,"escape":escape,
                "node":hit.map(|id|id.0),"path":hit.map(|id|view.tree.logical_node_path(id))});
            if hit.is_none() && !escape {
                self.report
                    .partial(json!({"code":"unresolved_bit","layer":layer}));
            }
        }
        if view.error_message.is_some() {
            self.report
                .partial(json!({"code":"parse_error","layer":layer}));
        }
        self.layers.push(meta);
        self.tree(
            &view.tree,
            layer,
            base,
            None,
            focus,
            Some((view, node.frame_id)),
        );
        Ok(())
    }

    fn tree(
        &mut self,
        tree: &SyntaxTree,
        layer: usize,
        base: Option<usize>,
        attachment: Option<Value>,
        focus: Option<BitPos>,
        context: Option<(&InspectView, Option<FrameId>)>,
    ) {
        let id = self.trees.len();
        let map = tree.coverage_map();
        let coverage = map.summary;
        let diagnostics = tree
            .diagnostics
            .iter()
            .take(128)
            .map(|d| json!({"node":d.node_id.0,"span":span(d.span,base)}))
            .collect::<Vec<_>>();
        self.trees.push(json!({"tree":id,"layer":layer,"attachment":attachment,
            "nodes":tree.nodes.len(),"omitted_ranges":coverage.omitted_ranges,
            "opaque_ranges":coverage.opaque_ranges,
            "omitted_entries":coverage.omitted_entries,"budget_exhausted":coverage.budget_exhausted,
            "root_ok":coverage.root_ok,"diagnostics":diagnostics,"diagnostic_count":tree.diagnostics.len(),
            "ebsp_escapes":tree.ebsp_escapes}));
        if coverage.is_partial() || !coverage.root_ok || !tree.diagnostics.is_empty() {
            self.report.partial(
                json!({"code":if coverage.budget_exhausted {"budget_exceeded"}
                else if !coverage.root_ok || !tree.diagnostics.is_empty() {"syntax_diagnostic"}
                else if coverage.opaque_ranges > 0 {"opaque_payload"}
                else {"omitted_ranges"},"tree":id}),
            );
        }
        let target = focus.and_then(|pos| match tree.node_at_bit(pos) {
            BitHit::Node(id) => Some(id),
            BitHit::EmulationPreventionByte { enclosing_node, .. } => enclosing_node,
            BitHit::None => None,
        });
        let cursor = self.request.cursor.unwrap_or(0);
        let limit = self.request.limit.unwrap_or(1000) as usize;
        let mut parent_depth = None;
        // Bound memory by the requested page. Node ids refer to this tree only,
        // including when its parent and a decoded attachment share the same ids.
        let mut page = std::collections::HashMap::new();
        for node_id in tree.preorder_ids() {
            let Some(node) = tree.get(node_id) else {
                continue;
            };
            if parent_depth.is_some_and(|d| node.depth <= d) {
                parent_depth = None;
            }
            if let Some(path) = self.request.path.as_deref() {
                if parent_depth.is_none() {
                    let name = tree.logical_node_path(node_id);
                    if !path_match(&name, path) && !path_match(&tree.node_path(node_id), path) {
                        continue;
                    }
                    parent_depth = Some(node.depth);
                }
            } else if focus.is_some() && target != Some(node_id) {
                continue;
            }
            if self
                .request
                .depth
                .is_some_and(|depth| node.depth.saturating_sub(parent_depth.unwrap_or(0)) > depth)
            {
                continue;
            }
            if self.matched >= cursor && self.rows.len() < limit {
                let mut row = node_row(tree, id, node, base, map.is_opaque(node_id));
                if self.request.explain {
                    let context = context.and_then(|(view, anchor)| {
                        let record = view.enclosing_sample(node.id).or(anchor)?;
                        Some((view, record))
                    });
                    row["explanation"] = explanation(FieldExplanation::new(node));
                    if !tree.length_bounds.is_empty() {
                        page.insert(node_id, self.rows.len());
                    }
                    if let Some((view, record)) = context {
                        if let Some(clock) = view.composition_clock(self.session, record, node.id) {
                            row["explanation"]["clock"] = json!(clock);
                        }
                        if let Some(width) = view.prefix_context(self.session, record, node.id) {
                            row["explanation"]["prefix_width"] = json!(width.binding.state);
                        }
                    }
                }
                self.rows.push(row);
            }
            self.matched += 1;
        }
        if !page.is_empty() {
            for read in LengthRead::in_tree(tree) {
                for endpoint in [read.prefix.id, read.payload.id] {
                    if let Some(&index) = page.get(&endpoint) {
                        self.rows[index]["explanation"]["length_bound"] =
                            length_bound(id, read, base);
                    }
                }
            }
        }
        // A transformed child owns its own buffer and coordinate system.
        // Neither the outer media base nor the outer focus carries over.
        if focus.is_some() && self.request.path.is_none() {
            return;
        }
        for (index, att) in tree.attachments.iter().enumerate() {
            if self.trees.len() >= 512 {
                self.report
                    .partial(json!({"code":"attachment_budget_exceeded"}));
                break;
            }
            let link = json!({"tree":id,"node":att.parent_node.0,
                "parent_path":tree.logical_node_path(att.parent_node),
                "index":tree.attachments[..index].iter().filter(|a|a.parent_node==att.parent_node).count(),
                "length":att.bytes.len(),"domain":"decoded","label":att.label});
            self.tree(&att.tree, layer, None, Some(link), None, None);
        }
    }

    pub fn finish(mut self, allow_absent_path: bool) -> Result<Report, ProbeError> {
        if self.request.deep && self.attempted == 0 {
            return Err(ProbeError::Unavailable(
                "no contextual unit in the selected layers, try --layer all or a coded record",
            ));
        }
        if !allow_absent_path
            && self.matched == 0
            && self.request.path.is_some()
            && self.report.status == "ok"
        {
            return Err(ProbeError::Usage(
                "field path does not exist in the selected syntax",
            ));
        }
        let end = self
            .request
            .cursor
            .unwrap_or(0)
            .saturating_add(self.rows.len());
        let next = (end < self.matched).then_some(end);
        self.report.coverage["matched_nodes"] = self.matched.into();
        self.report.coverage["unit_reads"] = self.attempted.into();
        self.report.data = json!({"layers":self.layers,"trees":self.trees,
            "rows":self.rows,"next_cursor":next});
        if let Some(fields) = self.evidence {
            self.report.include_evidence_context(self.session);
            let evidence = fields.finish();
            let unresolved = evidence.unresolved_fields();
            if unresolved > 0 {
                self.report
                    .partial(json!({"code":"unresolved_evidence_fields","count":unresolved}));
            }
            self.report.data["evidence"] = json!(evidence);
        }
        Ok(self.report)
    }
}

pub(super) fn path_match(full: &str, requested: &str) -> bool {
    full == requested
        || full
            .strip_suffix(requested)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn node_row(
    tree: &SyntaxTree,
    id: usize,
    n: &SyntaxNode,
    base: Option<usize>,
    opaque: bool,
) -> Value {
    let (kind, value) = match &n.value {
        SyntaxValue::Group => ("group", Value::Null),
        SyntaxValue::Incomplete => ("incomplete", Value::Null),
        SyntaxValue::Bool(v) => ("bool", json!(v)),
        SyntaxValue::Int(v) => ("int", json!(v)),
        SyntaxValue::UInt(v) => ("uint", json!(v)),
        SyntaxValue::Float(v) => ("float", json!(v)),
        SyntaxValue::Text(_) => ("redacted", Value::Null),
        SyntaxValue::BytesRange { start, len } => ("bytes", json!({"start":start,"length":len})),
        SyntaxValue::OmittedRange {
            start_index,
            end_index,
            total,
        } => (
            "omitted",
            json!({"start":start_index,"end":end_index,"total":total}),
        ),
    };
    json!({"tree":id, "node":n.id.0, "parent":n.parent.map(|v|v.0),
        "depth":n.depth,"path":tree.logical_node_path(n.id),"name":n.name(),"index":n.index,
        "type":kind,"value":value,"coding":format!("{:?}",n.coding),
        "status":format!("{:?}",n.status),"opaque":opaque,"unit":n.unit(),"span":span(n.span,base)})
}

fn span(bits: BitSpan, base: Option<usize>) -> Value {
    let start = bits.start.to_wire_bits();
    let end = bits.end.to_wire_bits();
    let media = base
        .and_then(|v| u64::try_from(v).ok()?.checked_mul(8))
        .and_then(|v| Some([v.checked_add(start)?, v.checked_add(end)?]));
    json!({"bits":[start,end],"media_bits":media, "effective_bits":bits.effective_bits,
        "order":format!("{:?}",bits.bit_order)})
}

/// The other endpoint need not be on this page. Keep its identity and local
/// position without expanding children, disclosing bytes or joining domains.
fn length_bound(tree: usize, read: LengthRead<'_>, base: Option<usize>) -> Value {
    let endpoint = |node: &SyntaxNode| {
        json!({"node":node.id.0,"key":node.desc.key,"span":span(node.span,base),
            "status":format!("{:?}",node.status)})
    };
    let progress = match read.progress {
        PayloadProgress::Consumed(n) => json!({"kind":"consumed","bytes":n}),
        PayloadProgress::ShortBy(n) => json!({"kind":"short_by","bytes":n}),
    };
    json!({"tree":tree,"prefix":endpoint(read.prefix),"payload":endpoint(read.payload),
        "declared_bytes":read.declared_bytes,"available_bytes":read.available_bytes,
        "progress":progress})
}

/// Preserve each association, including references shared by the value table
/// and the field. A citation makes no assertion about validation coverage.
fn explanation(reading: FieldExplanation) -> Value {
    let definition = reading.definition;
    let field = definition.field;
    let semantics = field.semantics;
    let value = definition.value.and_then(|entry| {
        let key = match entry.key {
            ValueKey::Exact(code) => json!({"exact":code}),
            ValueKey::Range(first, last) => json!({"first":first,"last":last}),
            ValueKey::Text(_) => return None,
        };
        Some(
            json!({"key":key,"label":entry.label,"status":format!("{:?}", entry.status),
            "summary":entry.summary}),
        )
    });
    let sources = definition
        .sources()
        .map(|(origin, reference)| {
            let spec = reference.spec;
            let publisher = match spec.publisher {
                Publisher::Other(name) => name.to_owned(),
                publisher => format!("{publisher:?}"),
            };
            json!({"origin":format!("{origin:?}"),"role":format!("{:?}",reference.role),
            "publisher":publisher,"document":spec.id,"edition":spec.edition,"title":spec.title,
            "kind":format!("{:?}",spec.kind),"clause":reference.clause,"url":reference.url()})
        })
        .collect::<Vec<_>>();
    json!({"key":field.key,"owner":field.owner.map(|o|o.key),"role":format!("{:?}",field.role),
        "summary":semantics.summary,"note":semantics.note,
        "value_domain":semantics.domain.map(|d|format!("{d:?}")),
        "quantity":semantics.quantity.map(|q|format!("{q:?}")),
        "citation_policy":format!("{:?}",semantics.citation_policy),
        "table":semantics.values.map(|t|t.name),"value":value,"sources":sources})
}

#[test]
fn negotiated_fields_keep_their_domain_with_or_without_a_static_table() {
    use analyzer_core::{ByteSource, SessionOrigin, inspect::inspect_target_bytes};
    use analyzer_inputs::{SessionBuilder, formats::RTSP, targets::RTP_PACKET};

    // PCMU in the static profile and one unbound one-byte extension.
    let raw = [
        0x90, 0, 0, 1, 0, 0, 0, 7, 0, 0, 0, 9, 0xbe, 0xde, 0, 1, 0x10, 0xaa, 0, 0, 0xff,
    ];
    let session = SessionBuilder::new(RTSP, SessionOrigin::LiveTransport)
        .finish(
            ByteSource::from_bytes("rtp", raw.to_vec().into()),
            Default::default(),
        )
        .unwrap();
    let view = inspect_target_bytes(
        &session,
        RTP_PACKET,
        "RTP",
        ByteBacking::StreamSlice {
            outer_range: 0..raw.len(),
            layer_range: 0..raw.len(),
        },
        None,
    )
    .unwrap();
    let explain = |path| explanation(FieldExplanation::new(view.tree.find_by_path(path).unwrap()));
    let pt = explain("header.flags.payload_type");
    assert_eq!(pt["value_domain"], "Negotiated");
    assert_eq!(pt["value"]["label"], "PCMU");
    let id = explain("header.header_extension.extension_data.entry[0].header.id");
    assert_eq!(id["value_domain"], "Negotiated");
    assert!(id["table"].is_null() && id["value"].is_null());
    let payload = explain("header.header_extension.extension_data.entry[0].payload");
    assert_eq!(payload["value_domain"], "Opaque");
    assert!(payload["value"].is_null());
    assert_eq!(explain("header.timestamp")["value_domain"], "Numeric");
    assert_eq!(explain("header.ssrc")["value_domain"], "Identifier");
}
