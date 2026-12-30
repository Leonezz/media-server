//! Indexed, read-only projections. Filtering precedes pagination. A record,
//! a reconstructed picture and a display event are independent identities.
use analyzer_core::{
    AnalysisSession, FieldRegistry, FieldValue, FilterExpr, FrameId, FrameKind, MediaFrame,
    RtpNegotiationId, TrackKind,
    presentation::{ActionKind, DisplayRelease},
    schema::{SyntaxLookup, lookup_syntax},
};
use analyzer_inputs::ingest::elementary::{
    FrameSyntax, VvcAlphaSampleEnd, VvcAlphaState, VvcAnnotation, VvcColourTransform,
    VvcColourTransformState, VvcColourVolumeStatus, VvcConstituentFrame, VvcDisplayState,
    VvcFaceDeclaration, VvcFaceInstance, VvcFacePrediction, VvcFaceRelease,
    VvcFaceVideoAssociation, VvcFaceVideoRole, VvcFaceVideoSignal, VvcFilmGrainState,
    VvcHashComponentCheck, VvcHashDeclaration, VvcHashMethod, VvcHashScope,
    VvcInclusionDeclaration, VvcMaskState, VvcNeuralDeclaration, VvcNeuralEntry,
    VvcNeuralFilterState, VvcNeuralMode, VvcNeuralRelease, VvcNeuralUpdateKind, VvcOrigin,
    VvcPictureMetadata, VvcPresentation, VvcProcessingDeclaration, VvcProcessingUpdateKind,
    VvcProjection, VvcRegionsState, VvcSeiSource, VvcSequenceMetadata, VvcSignedContentAssociation,
    VvcSignedContentIgnore, VvcSignedContentSignal, VvcSignedDeclaration, VvcTextDescriptionState,
    VvcTextOperation, VvcTextPurpose, VvcTextRelease, VvcTextUpdate, assemblies,
};
use analyzer_inputs::ingest::mp4::Mp4Av2Plane;
use analyzer_inputs::{
    DecoderParameters, Movie, MovieInventory, ParameterDeclaration, ParameterPhase,
    RtpParameterDelivery, ingest::mp4::Mp4Duration,
};
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    InputArgs, ProbeError,
    catalog::{codec_name, track_row},
    output::{Format, Report},
    selection::{Clock, Page, Selection},
};

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Entity {
    Tracks,
    Records,
    Packets,
    Transport,
    Signaling,
    Units,
    /// Installed AVC/HEVC parameter sets, or their individual slice consumers.
    Parameters,
    /// AVC/HEVC parameter change attempts in their original observation order.
    #[serde(rename = "parameter-changes")]
    ParameterChanges,
    Configs,
    /// Actual sample-prefix width declarations, bindings and framing failures.
    Framing,
    /// Fragmented MP4 duration choices in original fragment row order.
    Durations,
    Pictures,
    Displays,
    /// Effective VVC mask identities, region labels and objects by producer picture.
    Annotations,
    /// VVC text declarations and effective text IDs by producer picture.
    TextDescriptions,
    /// VVC processing orders and containers in the physical and selected AU.
    ProcessingOrders,
    /// VVC neural post-filter declarations and effective target IDs. No model execution.
    NeuralFilters,
    /// VVC generative face video declarations and output associations. No model execution.
    FaceVideo,
    /// VVC hash declarations and SPS component counts. Does not verify pixels.
    PictureHashes,
    /// VVC signed content declarations by producer picture. Does not verify signatures.
    SignedContent,
    Gops,
    Timing,
    Issues,
    Fields,
}

#[derive(Args)]
pub struct Query {
    pub entity: Entity,
    #[command(flatten)]
    pub input: InputArgs,
    #[command(flatten)]
    pub selection: Selection,
    /// Filter records using the analyzer expression language (see query fields).
    #[arg(long = "where", value_name = "EXPR")]
    pub predicate: Option<String>,
    /// Project record fields, e.g. frame.type,frame.size,packet.count.
    #[arg(long, value_delimiter = ',', value_name = "FIELD,...")]
    pub select: Vec<String>,
    /// Filter issues by diagnostic code.
    #[arg(long)]
    pub code: Option<String>,
    /// Look up live queue decisions by driver input sequence, including undelivered inputs.
    #[arg(long, value_name = "SEQ")]
    pub queue_frame_seq: Option<u64>,
    /// Select RTP configuration and receive events from one observed negotiation.
    #[arg(long, value_name = "ID", conflicts_with = "queue_frame_seq")]
    pub negotiation: Option<u64>,
    /// Select one receiver in that negotiation. Zero is a valid track key.
    #[arg(long, value_name = "KEY", requires = "negotiation")]
    pub track_key: Option<u64>,
    /// Select consumers of this declaration record (query framing or parameters).
    #[arg(long, value_name = "RECORD")]
    pub declared_by: Option<u32>,
    /// Samples using an exact description, given its packet, analyzer track and one-based entry.
    #[arg(long, value_name = "PACKET,TRACK,ENTRY", value_parser = parse_description, conflicts_with = "declared_by")]
    pub description: Option<analyzer_core::DescriptionId>,
    /// Select an MP4 movie fragment by packet ID (query durations).
    #[arg(long, value_name = "PACKET")]
    pub moof: Option<u32>,
    /// Use the exact duration declaration selected for this sample (query durations).
    #[arg(long, value_name = "RECORD")]
    pub same_source_as: Option<u32>,
    #[command(flatten)]
    pub page: Page,
    #[arg(long, value_enum, default_value_t)]
    pub format: Format,
}

pub struct Plan<'a> {
    query: &'a Query,
    predicate: Option<FilterExpr>,
}

fn parse_description(value: &str) -> Result<analyzer_core::DescriptionId, &'static str> {
    const USAGE: &str = "expected PACKET,TRACK,ENTRY with a one-based entry";
    let mut ids = value.split(',').map(str::parse::<u32>);
    let (Some(Ok(packet)), Some(Ok(track)), Some(Ok(entry)), None) =
        (ids.next(), ids.next(), ids.next(), ids.next())
    else {
        return Err(USAGE);
    };
    if entry == 0 {
        return Err(USAGE);
    }
    Ok(analyzer_core::DescriptionId {
        packet: analyzer_core::PacketId(packet),
        track: analyzer_core::TrackId(track),
        entry,
    })
}

fn check_field(field: &str) -> Result<(), ProbeError> {
    if let Some(path) = field.strip_prefix("syntax.") {
        if path.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'[' | b']' | b'-'))
        }) {
            return Ok(());
        }
    } else if FieldRegistry::builtin()
        .descriptors()
        .iter()
        .any(|d| d.key == field)
    {
        return Ok(());
    }
    Err(ProbeError::Usage("unknown field, see query fields"))
}

fn check_filter(expr: &FilterExpr) -> Result<(), ProbeError> {
    match expr {
        FilterExpr::And(a, b) | FilterExpr::Or(a, b) => {
            check_filter(a)?;
            check_filter(b)
        }
        FilterExpr::Not(v) => check_filter(v),
        FilterExpr::Cmp { field, .. } => check_field(field),
    }
}

impl Query {
    pub fn prepare(&self) -> Result<Plan<'_>, ProbeError> {
        if self.entity != Entity::Fields && !self.input.present() {
            return Err(ProbeError::Usage("expected a file or --demo"));
        }
        self.prepare_indexed()
    }

    pub fn prepare_indexed(&self) -> Result<Plan<'_>, ProbeError> {
        let selection = &self.selection;
        selection.validate()?;
        match self.entity {
            Entity::Fields if selection.constrained() || self.input.present() => {
                return Err(ProbeError::Usage(
                    "query fields describes the registry and takes no input or selection",
                ));
            }
            Entity::Transport if selection.constrained() => {
                return Err(ProbeError::Usage(
                    "transport events have independent IDs and clocks",
                ));
            }
            Entity::Tracks
                if selection.timed()
                    || selection.record.is_some()
                    || selection.records.is_some() =>
            {
                return Err(ProbeError::Usage("query tracks accepts --track only"));
            }
            _ => {}
        }
        if self.entity != Entity::Issues && self.code.is_some() {
            return Err(ProbeError::Usage("--code applies to query issues"));
        }
        if self.entity != Entity::Transport && self.queue_frame_seq.is_some() {
            return Err(ProbeError::Usage(
                "--queue-frame-seq applies to query transport",
            ));
        }
        if self.entity != Entity::Transport && self.negotiation.is_some() {
            return Err(ProbeError::Usage(
                "--negotiation applies to query transport",
            ));
        }
        if !matches!(self.entity, Entity::Framing | Entity::Parameters)
            && self.declared_by.is_some()
        {
            return Err(ProbeError::Usage(
                "--declared-by applies to query framing or parameters",
            ));
        }
        if self.entity != Entity::Framing && self.description.is_some() {
            return Err(ProbeError::Usage("--description applies to query framing"));
        }
        if self.entity != Entity::Durations
            && (self.moof.is_some() || self.same_source_as.is_some())
        {
            return Err(ProbeError::Usage(
                "--moof and --same-source-as apply to query durations",
            ));
        }
        if self.entity != Entity::Records && (self.predicate.is_some() || !self.select.is_empty()) {
            return Err(ProbeError::Usage(
                "--where and --select apply to query records",
            ));
        }
        if self.select.len() > 64 {
            return Err(ProbeError::Usage("select at most 64 fields"));
        }
        for (i, field) in self.select.iter().enumerate() {
            check_field(field)?;
            if self.select[..i].contains(field) {
                return Err(ProbeError::Usage("duplicate field in --select"));
            }
        }
        let predicate = if let Some(text) = &self.predicate {
            // The core parser builds a recursive expression. Bound the work before parsing.
            if text.len() > 4096 || text.matches(['!', '(', '&', '|']).count() > 256 {
                return Err(ProbeError::Usage("filter expression too large"));
            }
            let parsed = FilterExpr::parse(text)?
                .ok_or(ProbeError::Usage("expected a nonempty --where expression"))?;
            check_filter(&parsed)?;
            Some(parsed)
        } else {
            None
        };
        Ok(Plan {
            query: self,
            predicate,
        })
    }
}

impl Plan<'_> {
    pub fn execute(&self, session: Option<&AnalysisSession>) -> Result<Report, ProbeError> {
        let q = self.query;
        let mut records = RecordEvidence::default();
        let data = if q.entity == Entity::Fields {
            q.page
                .collect(FieldRegistry::builtin().descriptors().into_iter().map(|d| {
                    json!({
                        "key":d.key, "category":d.category, "type":d.value_type,
                        "description":d.description,"example":d.example,"values":d.enum_values,
                    })
                }))
        } else {
            let s = session.ok_or(ProbeError::Usage("expected an input"))?;
            q.selection.check(s)?;
            if matches!(
                q.entity,
                Entity::Pictures
                    | Entity::Displays
                    | Entity::Annotations
                    | Entity::TextDescriptions
                    | Entity::ProcessingOrders
                    | Entity::NeuralFilters
                    | Entity::FaceVideo
                    | Entity::PictureHashes
                    | Entity::SignedContent
            ) {
                let track = q.selection.track.or_else(|| {
                    q.selection
                        .record
                        .and_then(|id| s.frame(FrameId(id)))
                        .map(|f| f.track_id.0)
                });
                // An explicit track owns its index even if the range filters out
                // all rows. An empty range beyond EOF likewise cannot infer a track.
                // A display may be timed by a different producer, so leave time to rows.
                let records = q
                    .selection
                    .records
                    .as_ref()
                    .filter(|range| track.is_none() && s.frame(FrameId(range.start)).is_some());
                if !s.tracks.iter().any(|t| {
                    track.is_none_or(|id| t.id.0 == id)
                        && records.is_none_or(|range| {
                            let ids = s.track_frames(t.id);
                            ids.get(ids.partition_point(|id| id.0 < range.start))
                                .is_some_and(|id| id.0 < range.end)
                        })
                        && crate::catalog::presentation_available(s, t)
                }) {
                    return Err(ProbeError::Unavailable(
                        "no picture and display index for this selection, use query records",
                    ));
                }
            }
            self.rows(s, &mut records)?
        };
        let mut selection = json!(q.selection);
        selection["entity"] = json!(q.entity);
        selection["select"] = json!(q.select);
        selection["cursor"] = q.page.cursor.into();
        selection["limit"] = q.page.limit.into();
        if let Some(seq) = q.queue_frame_seq {
            selection["queue_frame_seq"] = seq.into();
        }
        if let Some(negotiation) = q.negotiation {
            selection["negotiation"] = negotiation.into();
            if let Some(track) = q.track_key {
                selection["track_key"] = track.into();
            }
        }
        if let Some(record) = q.declared_by {
            selection["declared_by"] = record.into();
        }
        if let Some(description) = q.description {
            selection["description"] = json!(description);
        }
        if let Some(packet) = q.moof {
            selection["moof"] = packet.into();
        }
        if let Some(record) = q.same_source_as {
            selection["same_source_as"] = record.into();
        }
        let mut report = Report::new("query", session, selection, data);
        if records.rows != 0 {
            report.coverage["rtp_parameter_records"] = json!({
                "scope":"page", "rows":records.rows, "incomplete":records.incomplete,
            });
            if records.incomplete != 0 {
                report.partial(json!({"code":"parameter_evidence_incomplete","scope":"page","rows":records.incomplete}));
            }
        }
        if matches!(
            q.entity,
            Entity::Transport
                | Entity::Signaling
                | Entity::Framing
                | Entity::Durations
                | Entity::Parameters
                | Entity::ParameterChanges
                | Entity::Units
                | Entity::Configs
        ) && let Some(session) = session
        {
            report.include_evidence_context(session);
        }
        if matches!(
            q.entity,
            Entity::Parameters | Entity::ParameterChanges | Entity::Units | Entity::Configs
        ) && let Some(session) = session
        {
            let coverage = session.parameter_coverage();
            report.coverage["parameters"] = json!(coverage);
            let complete = match q.entity {
                Entity::Configs | Entity::ParameterChanges => coverage.changes_complete(),
                _ => coverage.is_complete(),
            };
            if !complete {
                report.partial(json!({"code":"parameter_evidence_incomplete","scope":"snapshot","gaps":coverage}));
            }
        }
        if q.entity == Entity::Durations
            && let Some(index) = session.and_then(Movie::mp4_durations)
            && index.omitted() != 0
        {
            report.partial(json!({"code":"duration_rows_omitted","capture_total":index.omitted()}));
        }
        let incomplete = report.data["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v.get("field_status").is_some())
            .count();
        if incomplete != 0 {
            report.partial(json!({"code":"fields_unavailable","rows":incomplete}));
        }
        Ok(report)
    }

    fn rows(
        &self,
        s: &AnalysisSession,
        evidence: &mut RecordEvidence,
    ) -> Result<Value, ProbeError> {
        let q = self.query;
        let filter = &q.selection;
        let page = &q.page;
        let graph = s.presentation();
        let accept = |id: FrameId| s.frame(id).is_some_and(|f| filter.matches(s, f));
        let records = || s.frames.iter().filter(|f| filter.matches(s, f));
        Ok(match q.entity {
            Entity::Fields => unreachable!("no session required"),
            Entity::Tracks => page.collect(s.tracks.iter()
                .filter(|t| filter.track.is_none_or(|id| t.id.0 == id)).map(|t| track_row(s,t,true))),
            Entity::Records => page.collect_with(
                records().filter(|f| self.predicate.as_ref().is_none_or(|p| p.matches(f,s))),
                |f| record_row(s,f,&q.select,evidence),
            ),
            Entity::Timing => page.collect(records().map(|f| timing(s,f))),
            Entity::Durations => duration_rows(s, q)?,
            Entity::Framing => {
                let index = s.framing().ok_or(ProbeError::Unavailable(
                    "this input has no recorded sample framing decisions",
                ))?;
                let row = |f: &MediaFrame| json!({
                    "record":f.id, "track":f.track_id, "framing":s.framing_evidence(f.id)
                });
                let users = if let Some(id) = q.description {
                    Some(index.description_users(id).ok_or(ProbeError::Usage(
                        "expected a known sample width description",
                    ))?)
                } else if let Some(id) = q.declared_by {
                    Some(index.widths.users(FrameId(id)).ok_or(ProbeError::Usage(
                        "expected a framing declaration record",
                    ))?)
                } else {
                    None
                };
                if let Some(users) = users {
                    page.collect(users.iter().filter_map(|&id| s.frame(id))
                        .filter(|f| filter.matches(s, f)).map(row))
                } else {
                    page.collect(records().filter(|f|
                        index.widths.change(f.id).is_some() || index.widths.binding(f.id).is_some()
                    ).map(row))
                }
            }
            Entity::Packets => page.collect(s.packets.iter()
                .filter(|p| !filter.constrained() || p.all_frame_ids().any(accept))
                .map(|p| json!({"packet":p.id, "protocol":p.protocol,"sequence":p.seq,
                    "arrival_us":s.has_packet_arrivals.then_some(p.arrival_us),
                    "range":p.byte_range, "records":p.all_frame_ids().collect::<Vec<_>>(),
                    "target":p.inspect_target}))),
            Entity::Transport => transport_rows(s, q),
            Entity::Signaling => page.collect(s.signaling.iter()
                .filter(|e| !filter.constrained() || e.frame_id.is_some_and(accept)).map(|e| {
                    let mut row = json!({
                        "signaling":e.id,"protocol":e.protocol,"direction":e.direction,
                        "timestamp_us":e.timestamp_us,"record":e.frame_id, "unavailable":e.no_bytes_reason(),
                    });
                    if let Some(id) = s.queries().rtp_negotiation(e.id) {
                        row["rtp_negotiation"] = json!(id);
                    }
                    row
                })),
            Entity::Units => page.collect(records().flat_map(|f| f.sub_units.iter().enumerate().filter_map(move |(i,id)| {
                let unit = s.sub_unit(*id)?;
                let ranges = s.unit_ranges(unit);
                let mut row = json!({"record":f.id,"track":f.track_id,"sub_unit":i,"unit_id":id,
                    "kind":unit.kind,"target":unit.inspect_target,
                    "action":graph.action_for_unit(*id).map(|a| a.id.0)});
                // The physical range always refers to the original NAL. The
                // operating point can exclude or rewrite it for playback.
                if s.format == analyzer_inputs::formats::VVC_ANNEX_B
                    && let Some(index) = assemblies(s)
                {
                    row["vvc_projection"] = match index.vvc_projection(*id) {
                        VvcProjection::Original => "original",
                        VvcProjection::Excluded => "excluded",
                        VvcProjection::Rewritten(_) => "rewritten",
                    }.into();
            }
                if let Some(activation) = s.parameter_activation(*id) {
                    row["activation"] = json!(activation);
                } else if let Some(selection) = s.parameter_selection(*id) {
                    row["selection"] = json!(selection);
                }
                if let [range] = ranges {
                    row["range"] = json!(range);
                } else {
                    row["range"] = Value::Null;
                    row["source_ranges"] = json!(ranges);
                }
                Some(row)
            }))),
            Entity::ParameterChanges => page.collect(records().flat_map(|f| {
                s.parameter_changes(f.id).iter().map(move |change| {
                    let mut row = json!({"record": f.id, "track": f.track_id, "change": change});
                    if let Some(record) = s.rtp_parameter_record(f.id) {
                        row["rtp_parameter_source"] = json!(record.change_source(change));
                        if let Some(commit) = change.rtp_commit.and_then(|i| record.changes.get(i as usize)) {
                            row["rtp_commit"] = json!({
                                "version": commit.version, "sample_ordinal": commit.sample_ordinal,
                                "config_ordinal": commit.config_ordinal,
                            });
                        }
                    }
                    if change.phase == ParameterPhase::Description {
                        add_description(&mut row, s, f.id, change.ordinal as usize);
                    }
                    row
                })
            })),
            Entity::Parameters => parameter_rows(s, q)?,
            Entity::Configs => page.collect(records().flat_map(|f| {
                let updates = graph.actions_for_record(f.id).filter_map(|a| match a.kind {
                    ActionKind::Configure(id) => graph.configuration(id),
                    _ => None,
                }).map(|c| json!({"config":c.id.0,"record":c.record,"track":c.track,
                    "cause":format!("{:?}",c.cause),"generation":c.generation,
                    "previous":c.previous.map(|v| v.0),"description":c.description,"unit_ids":c.units,
                    "source_ranges":s.configuration_spans(c.id).map(|span| span.range).collect::<Vec<_>>()}));
                let mut updates = updates.peekable();
                let raw = f.kind == FrameKind::Config && updates.peek().is_none();
                updates.chain(raw.then(|| json!({"record":f.id,"track":f.track_id,"unit_ids":f.sub_units})))
                    .map(move |mut row| {
                        add_rtp_record(&mut row, s, f.id);
                        row
                    })
            })),
            Entity::Annotations | Entity::TextDescriptions | Entity::ProcessingOrders | Entity::NeuralFilters | Entity::FaceVideo | Entity::PictureHashes | Entity::SignedContent => {
                let index = assemblies(s);
                // Filter by the producer, even for an implicit release. Only
                // expand the selected page into owned JSON values.
                let rows = graph.pictures().iter().filter_map(|p| {
                    let a = graph.action(p.producer)?;
                    if !accept(a.record) {return None;}
                    let FrameSyntax::Vvc{ metadata:Some(metadata),.. } = &index?.for_action(a)?.syntax else { return None; };
                    Some((p,a,metadata.as_ref()))
                });
                let identify = |mut row: Value, p: &analyzer_core::presentation::Picture, a: &analyzer_core::presentation::DecodeAction| {
                    row["picture"] = p.id.0.into();
                    row["record"] = json!(a.record);
                    row["track"] = json!(a.track);
                    row["spatial"] = json!(p.layer.map(|l|l.spatial));
                    row
                };
                if q.entity == Entity::Annotations {
                    let items = rows.flat_map(|(p,a,m)| m.annotations().map(move |item| (p,a,item)));
                    page.collect_with(items, |(p,a,item)| identify(annotation_row(s,item), p, a))
                } else if q.entity == Entity::NeuralFilters {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = neural_rows(m);
                        (count, items.map(move |item|(p,a,item)))
                    });
                    page.collect_grouped(groups, |(p,a,item)| identify(neural_row(s,item), p, a))
                } else if q.entity == Entity::FaceVideo {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = face_rows(m);
                        (count, items.map(move |item|(p,a,item)))
                    });
                    page.collect_grouped(groups, |(p,a,item)| identify(face_row(s,item), p, a))
                } else if q.entity == Entity::PictureHashes {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = declaration_rows(m.picture_hash_declarations(), m.selected_picture_hash_declarations());
                        (count, items.map(move |(view, item)|(p,a,view,item)))
                    });
                    page.collect_grouped(groups, |(p,a,view,item)| identify(picture_hash_row(s,view,item), p, a))
                } else if q.entity == Entity::SignedContent {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = declaration_rows(m.signed_content_updates(), m.selected_signed_content_updates());
                        (count, items.map(move |(view, item)|(p,a,view,item)))
                    });
                    page.collect_grouped(groups, |(p,a,view,item)| identify(signed_content_row(s,view,item), p, a))
                } else if q.entity == Entity::ProcessingOrders {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = declaration_rows(m.processing_updates(), m.selected_processing_updates());
                        (count, items.map(move |(view, item)|(p,a,view,item)))
                    });
                    page.collect_grouped(groups, |(p,a,view,item)| identify(processing_row(s,view,item), p, a))
                } else {
                    let groups = rows.map(|(p,a,m)| {
                        let (count, items) = text_rows(m);
                        (count, items.map(move |item|(p,a,m,item)))
                    });
                    page.collect_grouped(groups, |(p,a,m,item)| identify(text_row(s,m,item), p, a))
                }
            }
            Entity::Pictures => page.collect(graph.pictures().iter().filter_map(|p| {
                let a = graph.action(p.producer)?;
                let display = graph.reconstruction_display(p.id).map(|event| event.id);
                if !accept(a.record) {
                    return None;
                }
                let mut row = json!({"picture":p.id.0,"action":a.id.0,"record":a.record,
                    "track":a.track,"config":a.configuration.map(|c|c.0),"unit_ids":a.units,
                    "display":display.map(|v| v.0),"output":p.output,"temporal":p.layer.map(|l|l.temporal),
                    "spatial":p.layer.map(|l|l.spatial)});
                crate::output::visual_fields(&mut row, s, a.record);
                if let Some(role) = graph.picture_plane(p.id) {
                    auxiliary_fields(&mut row, role);
                }
                if let Some(x) = p.layer.and_then(|l| l.extended) {
                    row["extended"] = json!(x);
                }
                if let Some(index) = assemblies(s)
                    && index.requested_av2_operating_point().is_some()
                    && let Some(frame) = index.for_action(a)
                {
                    av2_point_source(s,&mut row,index,frame);
                }
                // The actual point may change at a CVS boundary even when
                // the reader wasn't given an explicit override.
                if s.frame(a.record)?.codec == analyzer_inputs::codecs::VVC
                    && let Some(index) = assemblies(s)
                    && let Some(frame) = index.for_action(a)
                    && let FrameSyntax::Vvc { operating_point, poc, poc_lsb, layer, ref metadata, .. } = frame.syntax
                {
                    row["vvc_operating_point"] = crate::output::vvc_operating_point(operating_point);
                    // An OPI with htid_plus1 == 0 has additional restrictions
                    // even though its highest retained TemporalId is also zero.
                    row["vvc_htid_plus1"] = json!(operating_point.htid_plus1());
                    row["poc"] = json!(poc);
                    row["poc_lsb"] = json!(poc_lsb);
                    if let Some(metadata) = metadata {
                        vvc_metadata_fields(s, &mut row, metadata, layer.temporal, display.is_some());
                    }
                }
                Some(row)
            })),
            Entity::Displays => page.collect(graph.displays().iter().filter_map(|d| {
                let a = graph.action(d.trigger)?;
                let trigger = s.frame(a.record)?;
                // One trigger can release pictures with different composition times.
                let pts_us = s.display_time(d.id).and_then(|t| t.checked_micros());
                if !filter.matches_row(trigger, |clock| match clock {
                    Clock::Pts => pts_us,
                    Clock::Dts | Clock::Arrival if d.release == DisplayRelease::EndOfBitstream => None,
                    Clock::Dts | Clock::Arrival => clock.read(s, trigger),
                }) {
                    return None;
                }
                let target = d.target.ok();
                let producer = target.and_then(|id|graph.picture(id)).and_then(|p|graph.action(p.producer));
                let mut row = json!({"display":d.id.0,"action":a.id.0,"record":a.record,
                    "track":a.track,"picture":target.map(|v|v.0),"origin_record":producer.map(|p|p.record),
                    "pts_us":pts_us,"explicit_redisplay":graph.is_explicit_redisplay(d.id),
                    "missing":d.target.err().map(|e|e.to_string())});
                if let Some(record) = s.display_clock_record(d.id) {
                    crate::output::visual_fields(&mut row, s, record);
                }
                crate::output::display_release(&mut row, s, d.id);
                if let Some(index) = assemblies(s)
                    && index.requested_av2_operating_point().is_some()
                    && let Some(origin) = if graph.is_explicit_redisplay(d.id) { Some(a) } else { producer }
                    && let Some(frame) = index.for_action(origin)
                {
                    av2_point_source(s,&mut row,index,frame);
                }
                if let Some(producer) = producer
                && let Some(frame) = assemblies(s).and_then(|index| index.for_action(producer))
                && let FrameSyntax::Vvc { metadata: Some(metadata), layer, .. } = &frame.syntax
            {
                vvc_metadata_fields(s, &mut row, metadata, layer.temporal, true);
            }
            match s.mp4_av2_plane(d.id) {
                    Mp4Av2Plane::Independent => (),
                    Mp4Av2Plane::Auxiliary(role) => auxiliary_fields(&mut row, role),
                    Mp4Av2Plane::Colour { opacity } => row["alpha_display"] = json!(opacity.0),
                    Mp4Av2Plane::MissingOrAmbiguousOpacity => row["alpha_display"] = Value::Null,
                }
                Some(row)
            })),
            Entity::Gops => page.collect(gops(s,filter)),
            Entity::Issues => page.collect(s.diagnostics.iter()
                .filter(|d| q.code.as_ref().is_none_or(|code| code == &d.code))
                .filter(|d|filter.matches_issue(s,d))
                .map(|d| json!({"issue":d.id,"code":d.code,"severity":d.severity,"record":d.frame_id,
                    "packet":d.packet_id,"timestamp_ms":d.timestamp_ms,"measured_ms":d.measured_ms,
                    "threshold_ms":d.threshold_ms,"evidence":d.evidence}))),
        })
    }
}

fn av2_point_source(
    s: &AnalysisSession,
    row: &mut Value,
    index: &analyzer_inputs::ingest::elementary::AssemblyIndex,
    frame: &analyzer_inputs::ingest::elementary::FrameAssembly,
) {
    if let Some(binding) =
        index.av2_point_binding(analyzer_core::SubUnitId(frame.group.start as u32))
    {
        row["av2_operating_point_set"] = json!({
            "unit_id":binding.source,
            "record":s.sub_unit(binding.source).map(|u| u.frame_id),
        });
    }
}

fn transport_rows(session: &AnalysisSession, query: &Query) -> Value {
    let index = session.queries();
    let row = |event: &analyzer_core::TransportEvent| {
        let mut row = json!({
            "transport":event.id, "protocol":event.protocol, "direction":event.direction,
            "timestamp_us":event.timestamp_us,"wire_len":event.wire_len(),"unavailable":event.no_bytes_reason(),
        });
        let binding = |negotiation, track_key| {
            json!({
                "configuration": index.rtp_configuration(negotiation, track_key),
                "remote_sdp": index.rtp_remote_sdp(negotiation),
            })
        };
        if let Some(track) = index.rtp_track_config(event.id) {
            row["rtp_track"] = json!(track);
            row["rtp_binding"] = binding(track.negotiation, track.track_key);
        }
        if let Some(evidence) = index.rtp_evidence(event.id) {
            row["rtp"] = json!(evidence);
            // An absent negotiation carries no claim about a track, even
            // if a neighboring packet happens to have the same SSRC or PT.
            row["rtp_binding"] = evidence
                .negotiation
                .map_or(Value::Null, |id| binding(id, evidence.track_key));
            if let Some(packet) = evidence.packet_id.and_then(|id| session.packet(id)) {
                row["records"] = json!(packet.all_frame_ids().collect::<Vec<_>>());
            }
        }
        if let Some(receipt) = index.delivery_evidence(event.id) {
            row["delivery"] = json!(receipt);
        }
        if let Some(decision) = index.live_queue_decision(event.id) {
            row["live_queue"] = json!(decision);
            if let Some(seq) = query.queue_frame_seq
                && let Some((_, role)) = decision
                    .related_frames_with_roles()
                    .find(|&(id, _)| id == seq)
            {
                row["queue_role"] = json!(role);
            }
        }
        row
    };
    let selected = if let Some(seq) = query.queue_frame_seq {
        // Driver frame sequences can have no FrameId or several after replay.
        index.live_queue_events(seq)
    } else if let Some(id) = query.negotiation {
        index.rtp_track_events(RtpNegotiationId(id), query.track_key)
    } else {
        return query.page.collect(session.transport.iter().map(row));
    };
    query.page.collect(
        selected
            .into_iter()
            .flatten()
            .filter_map(|&event| session.transport_event(event))
            .map(row),
    )
}

/// A synthetic configuration has no contiguous payload. Its original
/// decoder record is inside the selected stsd entry, ordered by NAL ordinal.
fn add_description(row: &mut Value, session: &AnalysisSession, frame: FrameId, ordinal: usize) {
    if session
        .frame(frame)
        .is_some_and(|f| f.kind == FrameKind::Config)
        && let Some(record) = session.mp4_record(frame)
        && let Some(description) = session.mp4_description(frame)
    {
        row["description"] = json!({
            "init":record.init, "description_index":record.source.description_index,
            "record_range":description.record, "ordinal":ordinal,
        });
    }
}

fn vvc_sei_source(s: &AnalysisSession, origin: VvcSeiSource) -> Value {
    json!({
        "unit_id": origin.unit,
        "record": s.sub_unit(origin.unit).map(|unit| unit.frame_id),
        "rbsp_byte": origin.rbsp_byte,
    })
}

fn annotation_row(s: &AnalysisSession, annotation: VvcAnnotation<'_>) -> Value {
    let source = |origin| vvc_sei_source(s, origin);
    match annotation {
        VvcAnnotation::MaskPlane(plane) => json!({
            "kind":"mask_plane", "layer_id":plane.layer_id.get(),
            "source":plane.update.and_then(|u|u.id.local.mask).map(source),
            "object_count":plane.objects.as_ref().map(|o|o.len()),
        }),
        VvcAnnotation::Mask(layer, identity) => json!({
            "kind":"mask", "layer_id":layer.get(), "mask_id":identity.mask_id,
            "origin":identity.origin.and_then(|u|u.id.local.mask).map(source),
        }),
        VvcAnnotation::Label(id, at) => json!({
            "kind":"label","label_id":id,"source":at.message.id.local.regions.map(source),
            "update":at.update,
        }),
        VvcAnnotation::Object(id, obj) => json!({
            "kind":"object","object_id":id,"source":obj.source.message.id.local.regions.map(source),
            "update":obj.source.update,
            "label":obj.label.map(|(id,at)|json!({
                "label_id":id,"source":at.message.id.local.regions.map(source),"update":at.update,
            })),
            "box":obj.bounding_box.map(|(rect,at)|json!({
                "left":rect.ar_bounding_box_left,"top":rect.ar_bounding_box_top,
                "width":rect.ar_bounding_box_width,"height":rect.ar_bounding_box_height,
                "partial":rect.ar_partial_object_flag,"confidence":rect.ar_object_confidence,
                "source":at.message.id.local.regions.map(source),"update":at.update,
            })),
        }),
    }
}

fn vvc_output_state<T>(
    s: &AnalysisSession,
    event: &VvcPresentation<VvcDisplayState<T>>,
    describe: impl FnOnce(&T) -> Value,
) -> Value {
    let mut value = match &event.state {
        VvcDisplayState::Signalled(info) => {
            let mut value = describe(info);
            value["state"] = json!("signalled");
            value
        }
        VvcDisplayState::Cancelled => json!({"state":"cancelled"}),
        VvcDisplayState::Unknown => json!({"state":"unknown"}),
    };
    value["source"] = json!(event.source.map(|src| vvc_sei_source(s, src)));
    value
}

fn vvc_lighting_fields(s: &AnalysisSession, row: &mut Value, sequence: &VvcSequenceMetadata) {
    let source = |src| vvc_sei_source(s, src);
    for (name, update) in [
        (
            "vvc_mastering_display_update",
            sequence.mastering_display_update,
        ),
        ("vvc_content_light_update", sequence.content_light_update),
        (
            "vvc_ambient_viewing_update",
            sequence.ambient_viewing_update,
        ),
    ] {
        if let Some(origin) = update {
            row[name] = source(origin);
        }
    }
    if let Some(active) = &sequence.mastering_display {
        let display = &active.state;
        let (min, max) = display.h274_luminance();
        row["vvc_mastering_display"] = json!({
            "source": active.source.map(source),
            "primaries_xy_x50000": display.display_primaries.each_ref().map(|point| point.h274_xy()),
            "white_point_xy_x50000": display.h274_white_point(),
            "min_luminance_cd_m2_x10000": min,
            "max_luminance_cd_m2_x10000": max,
        });
    }
    if let Some(active) = &sequence.content_light {
        let (maximum, average) = active.state.upper_bounds();
        row["vvc_content_light"] = json!({
            "source": active.source.map(source),
            "max_cll_cd_m2": maximum, "max_fall_cd_m2": average,
        });
    }
    if let Some(active) = &sequence.ambient_viewing {
        let environment = &active.state;
        row["vvc_ambient_viewing"] = json!({
            "source": active.source.map(source),
            "illuminance_lux_x10000": environment.ambient_illuminance,
            "light_xy_x50000": [environment.ambient_light_x, environment.ambient_light_y],
        });
    }
}

fn vvc_colour_and_timing(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    temporal: u8,
    released: bool,
) {
    let source = |src| vvc_sei_source(s, src);
    if let Some(sequence) = &metadata.sequence {
        vvc_lighting_fields(s, row, sequence);
        if let Some(origin) = sequence.transfer_update {
            row["vvc_alternative_transfer_update"] = source(origin);
        }
        if let Some(active) = &sequence.transfer {
            row["vvc_alternative_transfer"] = json!({
                "source":active.source.map(source),
                "preferred_transfer_characteristics":u8::from(active.state.preferred_transfer_characteristics),
            });
        }
        if let Some(origin) = sequence.shutter_update {
            row["vvc_shutter_interval_update"] = source(origin);
        }
        if let Some(active) = &sequence.shutter {
            row["vvc_shutter_interval"] = json!({
                "source":active.source.map(source),
                "time_scale":active.state.sii_time_scale,
                "temporal_id":temporal, "ticks":active.state.ticks(temporal),
            });
        }
    }
    if let Some(origin) = metadata.local.content_colour_volume {
        row["vvc_content_colour_volume_update"] = source(origin);
    }
    if let Some(status) = metadata.volume_status {
        row["vvc_content_colour_volume_status"] = json!(match status {
            VvcColourVolumeStatus::Applicable => "applicable",
            VvcColourVolumeStatus::Ignored => "ignored",
            VvcColourVolumeStatus::Unknown => "unknown",
        });
    }
    if let Some(origin) = metadata.local.source_picture_timing {
        row["vvc_source_picture_timing_update"] = source(origin);
    }
    if !released {
        return;
    }
    if let Some(event) = &metadata.content_colour_volume {
        row["vvc_content_colour_volume"] = vvc_output_state(s, event, |v| {
            json!({"persistent":v.ccv_persistence_flag,
                "primaries":v.primaries.as_ref().map(|p|p.iter().map(|c|[c.ccv_primaries_x,c.ccv_primaries_y]).collect::<Vec<_>>()),
                "min_luminance":v.ccv_min_luminance_value,
                "max_luminance":v.ccv_max_luminance_value,
                "avg_luminance":v.ccv_avg_luminance_value})
        });
    }
    if let Some(event) = &metadata.source_picture_timing {
        row["vvc_source_picture_timing"] = vvc_output_state(s, event, |v| {
            let mut value = json!({"persistent":v.spti_persistence_flag,"matches_output":v.intervals.is_none()});
            if let Some(timing) = &v.intervals {
                // H.274 (109). A signed product of two u32 codes may
                // exceed i64. Preserve it exactly, including in JSON readers.
                let layer = timing.sublayer(temporal);
                value["interval"] = json!({
                    "source_type":timing.spti_source_type, "effective_source_type":timing.effective_source_type(),
                    "time_scale":timing.spti_time_scale,
                    "elemental_ticks":timing.spti_num_units_in_elemental_interval,
                    "direction":if timing.spti_direction_flag { "next" } else { "previous" },
                    "temporal_id":temporal, "scale":layer.map(|l|l.spti_sublayer_interval_scale_factor),
                    "synthesized":layer.map(|l|l.spti_sublayer_synthesized_picture_flag),
                    "signed_ticks":timing.signed_ticks(temporal).map(|v|v.to_string()),
                });
            }
            value
        });
    }
}

fn vvc_omnidirectional_fields(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    released: bool,
) {
    let local = &metadata.local.omnidirectional;
    for (field, origin) in [
        (
            "vvc_equirectangular_projection_update",
            local.equirectangular_projection,
        ),
        (
            "vvc_generalized_cubemap_projection_update",
            local.generalized_cubemap_projection,
        ),
        ("vvc_sphere_rotation_update", local.sphere_rotation),
        ("vvc_regionwise_packing_update", local.regionwise_packing),
        ("vvc_omni_viewport_update", local.omni_viewport),
    ] {
        if let Some(origin) = origin {
            row[field] = vvc_sei_source(s, origin);
        }
    }
    let Some(state) = metadata.omnidirectional.as_deref().filter(|_| released) else {
        return;
    };
    if let Some(event) = &state.equirectangular_projection {
        row["vvc_equirectangular_projection"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.erp_persistence_flag,
                "guard_band":v.guard_band.map(|g| json!({
                    "type":u8::from(g.erp_guard_band_type),
                    "left_width":g.erp_left_guard_band_width,
                    "right_width":g.erp_right_guard_band_width,
                })),
            })
        });
    }
    if let Some(event) = &state.generalized_cubemap_projection {
        row["vvc_generalized_cubemap_projection"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.gcmp_persistence_flag,
                "packing_type":u8::from(v.gcmp_packing_type),
                "mapping_function_type":u8::from(v.gcmp_mapping_function_type),
                "faces":v.faces.iter().map(|f| json!({
                    "index":u8::from(f.gcmp_face_index), "rotation":u8::from(f.gcmp_face_rotation)
                })).collect::<Vec<_>>(),
                "guard_band":v.guard_band.map(|g| json!({
                    "type":u8::from(g.gcmp_guard_band_type),
                    "exterior":g.gcmp_guard_band_boundary_exterior_flag,
                    "samples":u16::from(g.gcmp_guard_band_samples_minus1) + 1,
                })),
            })
        });
    }
    if let Some(event) = &state.sphere_rotation {
        row["vvc_sphere_rotation"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.sphere_rotation_persistence_flag,
                "yaw_degrees_q16":v.yaw_rotation,
                "pitch_degrees_q16":v.pitch_rotation,
                "roll_degrees_q16":v.roll_rotation,
            })
        });
    }
    if let Some(event) = &state.regionwise_packing {
        row["vvc_regionwise_packing"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.rwp_persistence_flag,
                "constituent_picture_matching":v.rwp_constituent_picture_matching_flag,
                "projected_width":v.rwp_proj_picture_width,"projected_height":v.rwp_proj_picture_height,
                "packed_width":v.rwp_packed_picture_width,"packed_height":v.rwp_packed_picture_height,
                "region_count":v.regions.len(),
            })
        });
    }
    if let Some(event) = &state.omni_viewport {
        row["vvc_omni_viewport"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.omni_viewport_persistence_flag, "id":u16::from(v.omni_viewport_id),
                "viewports":v.viewports.iter().map(|region| json!({
                    "azimuth_degrees_q16":region.omni_viewport_azimuth_centre,
                    "elevation_degrees_q16":region.omni_viewport_elevation_centre,
                    "tilt_degrees_q16":region.omni_viewport_tilt_centre,
                    "horizontal_degrees_q16":region.omni_viewport_hor_range,
                    "vertical_degrees_q16":region.omni_viewport_ver_range,
                })).collect::<Vec<_>>(),
            })
        });
    }
}

fn vvc_packing_fields(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    released: bool,
) {
    use VvcConstituentFrame::{Frame0, Frame1};

    if let Some(origin) = metadata.local.frame_packing {
        row["vvc_frame_packing_update"] = vvc_sei_source(s, origin);
    }
    let Some(event) = metadata.frame_packing.as_deref().filter(|_| released) else {
        return;
    };
    let number = |frame| match frame {
        Frame0 => 0,
        Frame1 => 1,
    };
    row["vvc_frame_packing"] = vvc_output_state(s, &event.presentation, |v| {
        let p = v
            .arrangement
            .expect("signalled frame packing has arrangement parameters");
        let previous = event.paired_with_previous.and_then(|unit| {
            let action = s.presentation().action_for_unit(unit)?;
            let ActionKind::Reconstruct(picture) = action.kind else {
                return None;
            };
            Some(json!({"record":action.record, "unit_id":unit, "picture":picture.0}))
        });
        json!({
            "id":u32::from(v.fp_arrangement_id), "type":u8::from(p.fp_arrangement_type),
            "interpretation":u8::from(p.fp_content_interpretation_type),
            "quincunx":p.fp_quincunx_sampling_flag, "field_views":p.fp_field_views_flag,
            "flipped_frame":p.flipped_frame().map(number),
            "grid_position_16ths":[p.grid_position(Frame0),p.grid_position(Frame1)],
            "self_contained":[p.fp_frame0_self_contained_flag,p.fp_frame1_self_contained_flag],
            "upsampled_aspect_ratio":v.fp_upsampled_aspect_ratio_flag,
            "persistent":p.fp_arrangement_persistence_flag,
            "signalled_constituent":p.temporal_frame().map(number),
            "constituent":event.constituent.map(number), "paired_with_previous":previous,
        })
    });
}

fn vvc_display_fields(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    released: bool,
) {
    if let Some(origin) = metadata.local.orientation {
        row["vvc_display_orientation_update"] = vvc_sei_source(s, origin);
    }
    if let Some(origin) = metadata.local.aspect_ratio {
        row["vvc_sample_aspect_ratio_update"] = vvc_sei_source(s, origin);
    }
    if let Some(vui) = metadata.vui_aspect_ratio {
        let source = vui.source.map(|origin| match origin {
            VvcOrigin::Unit(unit) => {
                json!({"unit_id":unit,"record":s.sub_unit(unit).map(|u|u.frame_id)})
            }
            VvcOrigin::Declared(record) => json!({"configuration_record":record}),
        });
        row["vvc_vui_aspect_ratio"] = json!({
            "idc":u8::from(vui.idc),"extended":vui.extended,
            "constant":vui.constant,"source":source,
        });
    }
    if !released {
        return;
    }
    if let Some(event) = &metadata.orientation {
        row["vvc_display_orientation"] = vvc_output_state(s, event, |info| {
            let transform = info.display_orientation_transform_type;
            json!({"transform_type":u8::from(transform),
                   "anticlockwise_degrees":transform.anticlockwise_degrees(),
                   "mirror_horizontal":transform.mirrors_horizontally(),
                   "persistent":info.display_orientation_persistence_flag})
        });
    }
    if let Some(event) = &metadata.aspect_ratio {
        row["vvc_sample_aspect_ratio"] = vvc_output_state(s, event, |info| {
            json!({
               "idc":u8::from(info.sari_aspect_ratio_idc),
               "extended":info.extended.map(|v|(v.sari_sar_width,v.sari_sar_height)),
               "persistent":info.sari_persistence_flag,
            })
        });
    }
    if metadata.vui_aspect_ratio.is_some() || metadata.aspect_ratio.is_some() {
        row["vvc_sample_size"] = json!(metadata.sample_size());
    }
}

fn vvc_transform_rows(s: &AnalysisSession, updates: &[VvcColourTransform]) -> Value {
    Value::Array(
        updates
            .iter()
            .map(|update| {
                let mut row = match update.state {
                    VvcColourTransformState::Signalled { persistent } => {
                        json!({"state":"signalled","persistent":persistent})
                    }
                    VvcColourTransformState::Cancelled => json!({"state":"cancelled"}),
                    VvcColourTransformState::Unknown => json!({"state":"unknown"}),
                };
                row["colour_transform_id"] = json!(update.colour_transform_id);
                row["source"] = json!(update.source.map(|src| vvc_sei_source(s, src)));
                row
            })
            .collect(),
    )
}

fn declaration_rows<'a, T: Eq>(
    physical: &'a [T],
    selected: &'a [T],
) -> (usize, impl Iterator<Item = (&'static str, &'a T)>) {
    let same = physical == selected;
    let view = if same { "both" } else { "physical" };
    let projected = if same { &[][..] } else { selected };
    let items = physical
        .iter()
        .map(move |u| (view, u))
        .chain(projected.iter().map(|u| ("selected", u)));
    (physical.len() + projected.len(), items)
}

fn picture_hash_row(s: &AnalysisSession, view: &str, update: &VvcHashDeclaration) -> Value {
    let d = &update.declaration;
    let (method, reserved) = match d.signal.method {
        VvcHashMethod::Md5 => ("md5", None),
        VvcHashMethod::Crc => ("crc", None),
        VvcHashMethod::Checksum => ("checksum", None),
        VvcHashMethod::Reserved(id) => ("reserved", Some(id)),
    };
    let (scope, ids) = match &d.scope {
        VvcHashScope::Picture => ("picture", &[][..]),
        VvcHashScope::OnlySubpicture(ids) => ("only_subpicture", ids.as_ref()),
        VvcHashScope::Subpictures(ids) => ("subpictures", ids.as_ref()),
    };
    let check = match d.check {
        VvcHashComponentCheck::Matches => "matches",
        VvcHashComponentCheck::Mismatch => "mismatch",
        VvcHashComponentCheck::IgnoredReservedMethod => "ignored_reserved_method",
    };
    json!({
        "view":view, "method":method, "reserved_method":reserved,
        "scope":scope, "subpicture_ids":ids, "single_component":d.signal.single_component,
        "component_check":check, "pixels_checked":false,
        "nal_index":d.nal, "rbsp_byte":d.rbsp_offset,
        "source":update.source.map(|src| vvc_sei_source(s, src)),
    })
}

fn inclusion_row(s: &AnalysisSession, update: VvcInclusionDeclaration) -> Value {
    let d = update.declaration;
    json!({
        "self_contained_signalled":d.self_contained_signalled,
        "psii_self_contained_clvs_flag":d.update.map(|u| u.psii_self_contained_clvs_flag),
        "nal_index":d.source.map(|at| at.0), "rbsp_byte":d.source.map(|at| at.1),
        "source":update.source.map(|src| vvc_sei_source(s, src)),
    })
}

fn signed_content_row(s: &AnalysisSession, view: &str, update: &VvcSignedDeclaration) -> Value {
    use VvcSignedContentSignal as Signal;
    let d = update.declaration;
    let mut row = match d.signal {
        Signal::Initialization(start) => json!({
            "kind":"initialization", "substreams":start.substreams,
            "implicit":start.implicit, "start":start.start, "sei_signing":start.signing,
            "ignored_for": start.ignore_reason.map(|r| match r {
                VvcSignedContentIgnore::HashMethod => "hash_method",
                VvcSignedContentIgnore::RetrievalMode => "retrieval_mode",
            }),
        }),
        Signal::Selection(sel) => json!({
            "kind":"selection", "substream_id":sel.dscs_verification_substream_id,
        }),
        Signal::Verification(end) => json!({
            "kind":"verification", "substream_id":end.dscv_verification_substream_id,
            "signature_bytes":end.dscv_signature.len, "end":end.dscv_signed_content_end_flag,
        }),
        Signal::InvalidInitialization => json!({"kind":"invalid_initialization"}),
        Signal::InvalidSelection => json!({"kind":"invalid_selection"}),
        Signal::InvalidVerification => json!({"kind":"invalid_verification"}),
    };
    row["association"] = match d.association {
        VvcSignedContentAssociation::Declared { aus_ago } => {
            json!({"state":"declared","aus_ago":aus_ago})
        }
        VvcSignedContentAssociation::Ignored => json!({"state":"ignored"}),
        VvcSignedContentAssociation::Unknown => json!({"state":"unknown"}),
    };
    row["system_id"] = json!(d.signal.id());
    row["signature_checked"] = false.into();
    row["view"] = view.into();
    row["whole_picture"] = d.whole_picture.into();
    row["nal_index"] = d.nal.into();
    row["rbsp_byte"] = d.rbsp_offset.into();
    row["source"] = json!(update.source.map(|src| vvc_sei_source(s, src)));
    row
}

fn processing_row(s: &AnalysisSession, view: &str, update: &VvcProcessingDeclaration) -> Value {
    let d = update.declaration;
    let mut row = match d.kind {
        VvcProcessingUpdateKind::Order { po_id, ignored } => {
            json!({"kind":"order","po_id":po_id,"ignored":ignored})
        }
        VvcProcessingUpdateKind::Nesting => json!({"kind":"nesting"}),
        VvcProcessingUpdateKind::InvalidOrder => json!({"kind":"invalid_order"}),
    };
    row["view"] = view.into();
    row["whole_picture"] = d.whole_picture.into();
    row["nal_index"] = d.nal.into();
    row["rbsp_byte"] = d.rbsp_offset.into();
    row["source"] = json!(update.source.map(|origin| vvc_sei_source(s, origin)));
    row
}

// H.274 §8.36. Layout prediction uses decoding order. Associations with
// a released base, fusion picture and translator use output order.
enum FaceRow<'a> {
    Local(&'static str, &'a VvcFaceDeclaration),
    Effective(&'a VvcFaceInstance),
    Omitted(usize),
}

fn face_rows(m: &VvcPictureMetadata) -> (usize, impl Iterator<Item = FaceRow<'_>>) {
    let (count, declarations) =
        declaration_rows(m.face_video_updates(), m.selected_face_video_updates());
    let (instances, omitted) = match m.face_video() {
        Some(VvcFaceRelease::Available(view)) => (view.as_ref(), None),
        Some(VvcFaceRelease::Omitted { count }) => (&[][..], Some(FaceRow::Omitted(*count))),
        None => (&[][..], None),
    };
    let len = count + instances.len() + usize::from(omitted.is_some());
    let rows = declarations
        .map(|(view, d)| FaceRow::Local(view, d))
        .chain(instances.iter().map(FaceRow::Effective))
        .chain(omitted);
    (len, rows)
}

fn face_row(s: &AnalysisSession, item: FaceRow<'_>) -> Value {
    let source = |value: Option<VvcSeiSource>| value.map(|src| vvc_sei_source(s, src));
    match item {
        FaceRow::Local(view, update) => {
            let d = update.declaration;
            let mode = |network: VvcNeuralMode| match network {
                VvcNeuralMode::Inline => json!({"mode":"inline"}),
                VvcNeuralMode::Uri => json!({"mode":"uri"}),
                VvcNeuralMode::Reserved(code) => json!({"mode":"reserved","code":code}),
            };
            let prediction = |kind: VvcFacePrediction| match kind {
                VvcFacePrediction::Keypoints => "keypoints",
                VvcFacePrediction::Matrices => "matrices",
                VvcFacePrediction::EnhancementMatrices => "enhancement_matrices",
            };
            let mut row = match d.signal {
                VvcFaceVideoSignal::Face {
                    id,
                    count,
                    base,
                    fusion,
                    network,
                    chroma_key,
                    prediction: layout,
                } => json!({"kind":"gfv","gfv_id":id,"gfv_cnt":count,"base":base,"fusion":fusion,
                       "network":network.map(mode),"chroma_key":chroma_key,"prediction":layout.map(prediction)}),
                VvcFaceVideoSignal::Enhancement {
                    id,
                    face_id,
                    count,
                    base,
                    network,
                    prediction: layout,
                    pupil_max,
                } => {
                    json!({"kind":"gefv","gefv_id":id,"gfv_id":face_id,"gfv_cnt":count,"base":base,
                       "network":network.map(mode),"prediction":layout.map(prediction),"pupil_max":pupil_max})
                }
                VvcFaceVideoSignal::InvalidFace => json!({"kind":"invalid_gfv"}),
                VvcFaceVideoSignal::InvalidEnhancement => json!({"kind":"invalid_gefv"}),
            };
            row["association"] = match d.association {
                VvcFaceVideoAssociation::Face => json!({"state":"face"}),
                VvcFaceVideoAssociation::Associated { nal, rbsp_offset } => {
                    json!({"state":"associated", "nal_index":nal,"rbsp_byte":rbsp_offset})
                }
                VvcFaceVideoAssociation::MissingFace => json!({"state":"missing_face"}),
                VvcFaceVideoAssociation::Ignored => json!({"state":"ignored"}),
                VvcFaceVideoAssociation::Unknown => json!({"state":"unknown"}),
            };
            row["decoding_base"] = json!(d.base.map(|base| json!({
                "aus_ago":base.aus_ago,"nal_index":base.nal,"rbsp_byte":base.rbsp_offset
            })));
            row["view"] = view.into();
            row["nal_index"] = d.nal.into();
            row["rbsp_byte"] = d.rbsp_offset.into();
            row["source"] = json!(source(update.source));
            row
        }
        FaceRow::Effective(e) => {
            let role = match e.role {
                VvcFaceVideoRole::Base => "base",
                VvcFaceVideoRole::Fusion => "fusion",
                VvcFaceVideoRole::Driving => "driving",
                VvcFaceVideoRole::Unknown => "unknown",
            };
            json!({"kind":"effective","gfv_id":e.gfv_id,"gfv_cnt":e.gfv_cnt,"role":role,
                "source":source(e.source),"base_source":source(e.base),
                "fusion_source":source(e.fusion),"translator_source":source(e.translator)})
        }
        FaceRow::Omitted(count) => json!({"kind":"history","state":"omitted","count":count}),
    }
}

// H.274 §8.28. A declaration can precede the released picture or
// arrive in a later AU. Resolve its original source only for the requested page.
enum NeuralRow<'a> {
    Local(&'static str, &'a VvcNeuralDeclaration),
    Effective(&'a VvcNeuralEntry),
    Omitted(usize),
}

fn neural_rows(m: &VvcPictureMetadata) -> (usize, impl Iterator<Item = NeuralRow<'_>>) {
    let (count, local) = declaration_rows(m.neural_updates(), m.selected_neural_updates());
    let (view, omitted) = match m.neural_filters() {
        Some(VvcNeuralRelease::Available(view)) => (Some(view), None),
        Some(VvcNeuralRelease::Omitted { count }) => (None, Some(NeuralRow::Omitted(*count))),
        None => (None, None),
    };
    let len = count + view.map_or(usize::from(omitted.is_some()), |v| v.len());
    let rows = local
        .map(|(view, item)| NeuralRow::Local(view, item))
        .chain(
            view.into_iter()
                .flat_map(|v| v.entries())
                .map(NeuralRow::Effective),
        )
        .chain(omitted);
    (len, rows)
}

fn neural_row(s: &AnalysisSession, item: NeuralRow<'_>) -> Value {
    match item {
        NeuralRow::Local(view, update) => {
            let d = update.declaration;
            let mut row = match d.kind {
                VvcNeuralUpdateKind::Characteristics { id, base, ignored } => {
                    json!({"kind":"characteristics","id":id,"base":base,"ignored":ignored})
                }
                VvcNeuralUpdateKind::Activation {
                    target_id,
                    base,
                    persistent,
                } => {
                    json!({"kind":"activation","target_id":target_id,"base":base,"persistent":persistent})
                }
                VvcNeuralUpdateKind::Cancel { target_id } => {
                    json!({"kind":"cancel","target_id":target_id})
                }
                VvcNeuralUpdateKind::InvalidCharacteristics => {
                    json!({"kind":"invalid_characteristics"})
                }
                VvcNeuralUpdateKind::InvalidActivation => json!({"kind":"invalid_activation"}),
            };
            row["view"] = view.into();
            row["whole_picture"] = d.whole_picture.into();
            row["before_first_vcl"] = d.before_first_vcl.into();
            row["target_known"] = d.target_known.into();
            row["nal_index"] = d.nal.into();
            row["rbsp_byte"] = d.rbsp_offset.into();
            row["source"] = json!(update.source.map(|src| vvc_sei_source(s, src)));
            row
        }
        NeuralRow::Effective(entry) => {
            let source = |src| {
                assemblies(s)
                    .and_then(|index| index.vvc_message_source(src))
                    .map(|src| vvc_sei_source(s, src))
            };
            let mut row = match entry.state {
                VvcNeuralFilterState::Activated {
                    persistent,
                    base,
                    update,
                } => json!({
                    "state":"activated","persistent":persistent,
                    "base_source":source(base),"update_source":update.and_then(source)
                }),
                VvcNeuralFilterState::Cancelled => json!({"state":"cancelled"}),
                VvcNeuralFilterState::Unknown => json!({"state":"unknown"}),
            };
            row["kind"] = "effective".into();
            row["target_id"] = entry.target_id.into();
            row["source"] = json!(source(entry.source));
            row
        }
        NeuralRow::Omitted(count) => json!({"kind":"history","state":"omitted","count":count}),
    }
}

// H.274 §8.35. One picture can inherit thousands of text IDs. Expand only
// the requested page, never the Cartesian product of IDs and display events.
enum TextRow<'a> {
    Update(&'a VvcTextUpdate),
    Effective(VvcTextPurpose, u16),
    Omitted(usize),
}

fn text_rows(m: &VvcPictureMetadata) -> (usize, impl Iterator<Item = TextRow<'_>>) {
    let (view, omitted) = match m.text_descriptions() {
        Some(VvcTextRelease::Available(view)) => (Some(view), None),
        Some(VvcTextRelease::Omitted { count }) => (None, Some(TextRow::Omitted(*count))),
        None => (None, None),
    };
    let updates = m.text_description_updates();
    let len = updates.len() + view.map_or(usize::from(omitted.is_some()), |v| v.len());
    let rows = updates
        .iter()
        .map(TextRow::Update)
        .chain(
            view.into_iter()
                .flat_map(|v| v.entries())
                .map(|e| TextRow::Effective(e.purpose, e.id)),
        )
        .chain(omitted);
    (len, rows)
}

fn text_row(s: &AnalysisSession, m: &VvcPictureMetadata, item: TextRow<'_>) -> Value {
    match item {
        TextRow::Update(update) => {
            let declaration = update.declaration;
            let signal = declaration.signal;
            let mut row = match signal.operation {
                VvcTextOperation::Cancelled => json!({"state":"cancelled"}),
                VvcTextOperation::Signalled {
                    persistent,
                    count,
                    omitted,
                } => text_signal(persistent, count, omitted),
            };
            row["kind"] = "update".into();
            row["purpose"] = u8::from(signal.purpose).into();
            row["text_id"] = json!(signal.id);
            row["whole_picture"] = declaration.whole.into();
            row["source"] = json!(update.source.map(|src| vvc_sei_source(s, src)));
            if signal.ignored() {
                row["ignored"] = true.into();
            }
            row
        }
        TextRow::Effective(purpose, id) => {
            let Some(VvcTextRelease::Available(view)) = m.text_descriptions() else {
                unreachable!("text key came from this view");
            };
            let entry = view.get(purpose, id).expect("key in immutable view");
            let mut row = match entry.state {
                VvcTextDescriptionState::Unknown => json!({"state":"unknown"}),
                VvcTextDescriptionState::Signalled {
                    persistent,
                    count,
                    omitted,
                } => text_signal(persistent, count, omitted),
            };
            row["kind"] = "effective".into();
            row["purpose"] = u8::from(purpose).into();
            row["text_id"] = id.into();
            row["source"] = json!(
                assemblies(s)
                    .and_then(|i| i.vvc_message_source(entry.source))
                    .map(|src| vvc_sei_source(s, src))
            );
            row
        }
        TextRow::Omitted(count) => json!({"kind":"history","state":"omitted","count":count}),
    }
}

fn text_signal(persistent: bool, count: u16, omitted: bool) -> Value {
    json!({"state":"signalled","persistent":persistent,"strings":count,"omitted":omitted})
}

fn vvc_imaging_fields(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    released: bool,
) {
    for (name, update) in [
        (
            "vvc_phase_indication_update",
            metadata.local.phase_indication,
        ),
        ("vvc_modality_update", metadata.local.modality),
        ("vvc_image_format_update", metadata.local.image_format),
        ("vvc_ai_usage_update", metadata.local.ai_usage),
        ("vvc_packed_regions_update", metadata.local.packed_regions),
        (
            "vvc_packed_regions_carrier",
            metadata.local.packed_regions_carrier,
        ),
        (
            "vvc_encoder_optimization_update",
            metadata.local.encoder_optimization,
        ),
    ] {
        if let Some(source) = update {
            row[name] = vvc_sei_source(s, source);
        }
    }
    let hashes = metadata.picture_hash_declarations();
    let selected = metadata.selected_picture_hash_declarations();
    if !hashes.is_empty() || !selected.is_empty() {
        row["vvc_picture_hash_declarations"] = hashes.len().into();
        row["vvc_selected_picture_hash_declarations"] = selected.len().into();
    }
    let inclusion = metadata.parameter_sets_inclusion();
    let selected = metadata.selected_parameter_sets_inclusion();
    if inclusion.is_some() || selected.is_some() {
        row["vvc_parameter_sets_inclusion"] = inclusion.map(|d| inclusion_row(s, d)).into();
        row["vvc_selected_parameter_sets_inclusion"] = selected.map(|d| inclusion_row(s, d)).into();
    }
    if !metadata.signed_content_updates().is_empty() {
        row["vvc_signed_content_updates"] = metadata.signed_content_updates().len().into();
    }
    if !metadata.face_video_updates().is_empty() {
        row["vvc_face_video_updates"] = metadata.face_video_updates().len().into();
    }
    if let Some(face) = metadata.face_video() {
        row["vvc_face_video"] = match face {
            VvcFaceRelease::Available(view) => json!({"count":view.len(),"omitted":false}),
            VvcFaceRelease::Omitted { count } => json!({"count":count,"omitted":true}),
        };
    }
    if !metadata.neural_updates().is_empty() {
        row["vvc_neural_updates"] = metadata.neural_updates().len().into();
    }
    let processing = metadata.processing_updates();
    if !processing.is_empty() {
        row["vvc_processing_updates"] = processing.len().into();
    }
    let updates = metadata.text_description_updates();
    if !updates.is_empty() {
        row["vvc_text_updates"] = updates.len().into();
    }
    if !metadata.colour_transform_updates().is_empty() {
        row["vvc_colour_transform_updates"] =
            vvc_transform_rows(s, metadata.colour_transform_updates());
    }
    if !released {
        return;
    }
    if let Some(filters) = metadata.neural_filters() {
        row["vvc_neural_filters"] = match filters {
            VvcNeuralRelease::Available(view) => json!({"count":view.len(),"omitted":false}),
            VvcNeuralRelease::Omitted { count } => json!({"count":count,"omitted":true}),
        };
    }
    if let Some(text) = metadata.text_descriptions() {
        row["vvc_text_descriptions"] = match text {
            VvcTextRelease::Available(view) => json!({"count":view.len(),"omitted":false}),
            VvcTextRelease::Omitted { count } => json!({"count":count,"omitted":true}),
        };
    }
    if let Some(event) = &metadata.image_format {
        row["vvc_image_format"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.persistent, "count":v.count, "reserved":v.reserved, "omitted":v.omitted,
            })
        });
    }
    if let Some(event) = &metadata.packed_regions {
        row["vvc_packed_regions"] = vvc_output_state(s, event, |v| {
            // An association can include layers with no picture in this AU.
            let ids = |mask: u64| {
                (0..u64::BITS)
                    .filter(|i| mask & (1u64 << i) != 0)
                    .collect::<Vec<_>>()
            };
            json!({
                "carrier_layer":v.carrier.get(), "region_count":v.region_count,
                "associated_layers":ids(v.associated_layers), "present_layers":ids(v.present_layers),
                "persistent":v.persistent,
            })
        });
    }
    if let Some(event) = &metadata.ai_usage {
        row["vvc_ai_usage"] = vvc_output_state(s, event, |v| {
            json!({
                "persistent":v.persistent, "count":v.count, "has_reserved":v.has_reserved, "omitted":v.omitted,
            })
        });
    }
    if !metadata.colour_transforms().is_empty() {
        row["vvc_colour_transforms"] = vvc_transform_rows(s, metadata.colour_transforms());
    }
    if let Some(event) = &metadata.phase_indication {
        row["vvc_phase_indication"] = vvc_output_state(s, event, |v| {
            json!({
                "horizontal": {"numerator":v.pi_hor_phase_num, "denominator":u16::from(v.pi_hor_phase_den_minus1)+1},
                "vertical": {"numerator":v.pi_ver_phase_num, "denominator":u16::from(v.pi_ver_phase_den_minus1)+1},
            })
        });
    }
    if let Some(event) = &metadata.modality {
        row["vvc_modality"] = vvc_output_state(s, event, |v| {
            json!({
                "modality_type":u8::from(v.mi_modality_type),
                "persistent":v.mi_modality_info_persistence_flag,
                "ignores_vui_colour":v.ignores_vui_colour(),
                "min_wavelength_fm":v.spectrum.and_then(|range|range.min_femtometres()).map(|n| n.to_string()),
                "max_wavelength_fm":v.spectrum.and_then(|range|range.max_femtometres()).map(|n| n.to_string()),
            })
        });
    }
    if let Some(event) = &metadata.encoder_optimization {
        row["vvc_encoder_optimization"] = vvc_output_state(s, &event.presentation, |v| {
            json!({
                "persistent":v.eoi_persistence_flag,
                "for_human_viewing_idc":u8::from(v.eoi_for_human_viewing_idc),
                "for_machine_analysis_idc":u8::from(v.eoi_for_machine_analysis_idc),
                "type":v.effective_type(),
                "object_based_idc":v.effective_object_based_idc(),
                "quant_threshold_delta":v.eoi_quant_threshold_delta,
                "pic_quant_object_flag":v.eoi_pic_quant_object_flag,
                "pic_quant":event.pic_quant,
                "source_picture_indicated":event.source_picture_indicated,
                "temporal_resampling_type_flag":v.eoi_temporal_resampling_type_flag,
                "num_int_pics":v.eoi_num_int_pics,
                "original_size":v.original_size(),
                "spatial_hor_resampling_type_idc":v.eoi_spatial_hor_resampling_type_idc.map(u8::from),
                "spatial_ver_resampling_type_idc":v.eoi_spatial_ver_resampling_type_idc.map(u8::from),
                "privacy_protection_method_idc":v.effective_privacy_protection_method_idc(),
                "privacy_info_type":v.effective_privacy_info_type(),
            })
        });
    }
}

fn vvc_metadata_fields(
    s: &AnalysisSession,
    row: &mut Value,
    metadata: &VvcPictureMetadata,
    temporal: u8,
    released: bool,
) {
    vvc_display_fields(s, row, metadata, released);
    vvc_packing_fields(s, row, metadata, released);
    vvc_omnidirectional_fields(s, row, metadata, released);
    vvc_imaging_fields(s, row, metadata, released);
    vvc_colour_and_timing(s, row, metadata, temporal, released);
    let source = |origin| vvc_sei_source(s, origin);
    if let Some((origin, _)) = metadata.scalability {
        row["vvc_sdi"] = json!({
            "source": source(origin),
            "aux_id": metadata.auxiliary_id(),
        });
    }
    if let Some(active) = &metadata.alpha_samples {
        let end = active.end.map(|reason| match reason {
            VvcAlphaSampleEnd::ReplacedBy(id) => json!({
                "reason":"replaced", "record":id.frame, "unit_id":id.unit,
            }),
            VvcAlphaSampleEnd::EndOfClvs(layer) => {
                json!({"reason":"end_of_clvs","layer_id":layer.get()})
            }
            VvcAlphaSampleEnd::EndOfBitstream => json!({"reason":"end_of_bitstream"}),
        });
        row["vvc_alpha_samples"] = json!({
            "layer_id":active.samples.layer_id.get(),
            "associated_primary_layers":active.samples.associated_primary_layers().map(|layer| layer.get()).collect::<Vec<_>>(),
            "end":end,
        });
    }
    if let Some(origin) = metadata.local.alpha_channel {
        row["vvc_alpha_channel_update"] = source(origin);
    }
    if let Some(alpha) = metadata.alpha_channel {
        let mut value = match alpha.state {
            VvcAlphaState::Signalled(info) => json!({
                "state":"signalled",
                "use_idc":u8::from(info.alpha_channel_use_idc),
                "bit_depth":8 + info.alpha_channel_bit_depth_minus8,
                "transparent_value":info.alpha_transparent_value,
                "opaque_value":info.alpha_opaque_value,
                "increment":info.alpha_channel_incr_flag,
                "clip_type":info.alpha_channel_clip_type_flag,
            }),
            VvcAlphaState::Cancelled => json!({"state":"cancelled"}),
            VvcAlphaState::Unknown => json!({"state":"unknown"}),
        };
        value["source"] = json!(alpha.source.map(source));
        row["vvc_alpha_channel"] = value;
    }
    if let Some(origin) = metadata.local.film_grain {
        row["vvc_film_grain_update"] = source(origin);
    }
    if let Some(grain) = metadata.film_grain {
        let mut value = match grain.state {
            VvcFilmGrainState::Signalled { persistent } => {
                json!({"state":"signalled","persistent":persistent})
            }
            VvcFilmGrainState::Cancelled => json!({"state":"cancelled"}),
            VvcFilmGrainState::Unknown => json!({"state":"unknown"}),
        };
        value["source"] = json!(grain.source.map(source));
        row["vvc_film_grain"] = value;
    }
    if let Some(origin) = metadata.local.mask {
        row["vvc_omi_update"] = source(origin);
    }
    if let Some(origin) = metadata.local.regions {
        row["vvc_regions_update"] = source(origin);
    }
    if let Some(event) = &metadata.object_masks {
        let mut value = match &event.state {
            VvcMaskState::Applied(planes) => json!({"state":"applied","planes":planes.len()}),
            VvcMaskState::Cancelled => json!({"state":"cancelled"}),
            VvcMaskState::Ignored => json!({"state":"ignored"}),
            VvcMaskState::Unknown => json!({"state":"unknown"}),
        };
        value["source"] = json!(event.source.id.local.mask.map(source));
        row["vvc_omi"] = value;
    }
    if let Some(event) = &metadata.annotated_regions {
        let mut value = match &event.state {
            VvcRegionsState::Applied(table) => json!({
                "state":"applied","labels":table.labels.len(),"objects":table.objects().count(),
                "occluded":table.format.occluded,"partial_present":table.format.partial_present,
                "confidence_bits":table.format.confidence_bits,
            }),
            VvcRegionsState::Cancelled => json!({"state":"cancelled"}),
            VvcRegionsState::Unknown => json!({"state":"unknown"}),
        };
        value["source"] = json!(event.source.id.local.regions.map(source));
        row["vvc_regions"] = value;
    }
    if let Some(depth) = &metadata.depth {
        let value = &depth.value;
        row["vvc_depth"] = json!({
            "source": source(depth.source),
            "type": value.depth_representation_type.code(),
            "z_near": value.z_near.value(),
            "z_far": value.z_far.value(),
            "d_min": value.d_min.value(),
            "d_max": value.d_max.value(),
            "disparity_ref_view_id": value.disparity_ref_view_id,
            "nonlinear_points": value.depth_nonlinear_representation_model.len(),
        });
    }
}

fn auxiliary_fields(row: &mut Value, role: analyzer_core::presentation::AuxiliaryPlane) {
    use analyzer_core::presentation::AuxiliaryPlane::*;
    row["auxiliary"] = json!(match role {
        Alpha => "alpha",
        Depth => "depth",
        ObjectMask => "object_mask",
        Segmentation => "segmentation",
        GainMap => "gain_map",
        Unspecified(_) => "unspecified",
        Reserved(_) => "reserved",
        Conflicting => "conflicting",
    });
    if let Unspecified(code) | Reserved(code) = role {
        row["auxiliary_type"] = json!(code);
    }
}

fn add_declaration_source(
    row: &mut Value,
    session: &AnalysisSession,
    declaration: ParameterDeclaration,
) {
    add_description(row, session, declaration.frame, declaration.ordinal);
    if let Some(source) = session.rtp_parameter_source(declaration) {
        row["rtp_parameter_source"] = json!(source);
    }
}

// The producer's record includes retained parameters that did not install
// new owners. Keep this list once per record, independent of the number of
// slice consumers. Individual decisions are paged by parameter-changes.
fn add_rtp_record(
    row: &mut Value,
    session: &AnalysisSession,
    frame: FrameId,
) -> Option<RtpParameterDelivery> {
    let delivery = session.rtp_parameter_delivery(frame)?;
    let mut evidence = if let Some(record) = session.rtp_parameter_record(frame) {
        let mut fields = json!(record.kind);
        fields["table"] = record.table.into();
        fields["epoch"] = record.epoch.into();
        fields["revision"] = record.revision.into();
        fields["binding"] = record.binding.into();
        fields["commits"] = json!(record.commits);
        fields["selected_after"] = json!(record.selected_after);
        fields["retained_changes"] = record.changes.len().into();
        fields["clipped"] = record.clipped().into();
        fields["omitted"] = record.omitted.into();
        fields["parameters"] = Value::Array(
            record
                .parameters
                .iter()
                .map(|(ordinal, source)| json!({"ordinal":ordinal,"source":source}))
                .collect(),
        );
        fields
    } else {
        json!({})
    };
    evidence["delivery"] = json!(delivery);
    row["rtp_parameter_record"] = evidence;
    Some(delivery)
}

fn parameter_rows(session: &AnalysisSession, q: &Query) -> Result<Value, ProbeError> {
    let coverage = session.parameter_coverage();
    let filter = &q.selection;
    if let Some(id) = q.declared_by {
        let frame = FrameId(id);
        let declarations = session.parameter_declarations(frame);
        if declarations.is_none()
            && (session.frame(frame).is_none() || !coverage.may_have_missing_declaration(frame))
        {
            return Err(ProbeError::Usage("expected a parameter declaration record"));
        }
        return Ok(q
            .page
            .collect(declarations.into_iter().flatten().flat_map(|&declaration| {
                session
                    .parameter_users(declaration)
                    .into_iter()
                    .flatten()
                    .filter_map(move |&unit| {
                        let frame = session.frame(session.sub_unit(unit)?.frame_id)?;
                        filter.matches(session, frame).then(|| {
                            let mut row = json!({
                                "declaration":declaration, "record":frame.id,
                                "track":frame.track_id, "unit_id":unit,
                            });
                            add_declaration_source(&mut row, session, declaration);
                            row
                        })
                    })
            })));
    }
    Ok(q.page.collect(
        session
            .frames
            .iter()
            .filter(|f| filter.matches(session, f))
            .flat_map(|f| {
                session
                    .parameter_declarations(f.id)
                    .into_iter()
                    .flatten()
                    .map(move |&declaration| {
                        let count = session
                            .parameter_users(declaration)
                            .map_or(0, |users| users.len());
                        let mut row = json!({
                            "record":f.id, "track":f.track_id, "declaration":declaration,
                            "users":coverage.is_complete().then_some(count),
                        });
                        add_declaration_source(&mut row, session, declaration);
                        if !coverage.is_complete() {
                            row["known_users"] = count.into();
                        }
                        row
                    })
            }),
    ))
}

fn duration_rows(session: &AnalysisSession, q: &Query) -> Result<Value, ProbeError> {
    use analyzer_inputs::ingest::mp4::Mp4DurationLookup;

    let index = session.mp4_durations().ok_or(ProbeError::Unavailable(
        "this input has no recorded fragment duration decisions",
    ))?;
    let moof = q.moof.map(analyzer_core::PacketId);
    if moof.is_some_and(|id| session.mp4_box_type(id) != Some(*b"moof")) {
        return Err(ProbeError::Usage("expected a moof packet"));
    }
    // Use the declaration identity selected at layout time. Equal tick counts,
    // track IDs and even fragment offsets can occur under different defaults.
    let rows: Box<dyn Iterator<Item = &Mp4Duration> + '_> = if let Some(id) = q.same_source_as {
        let frame = crate::selection::record(session, id, None)?;
        match session.mp4_duration_source(frame.id) {
            Mp4DurationLookup::Declared(source) => Box::new(index.uses(source)),
            // Keep the normal page and capture-wide omission diagnostic.
            Mp4DurationLookup::Omitted => Box::new(std::iter::empty()),
            Mp4DurationLookup::Unavailable => {
                return Err(ProbeError::Unavailable(
                    "no duration declaration recorded for this sample",
                ));
            }
        }
    } else if let Some(id) = q.selection.record {
        Box::new(index.sample(FrameId(id)).into_iter())
    } else if let Some(id) = moof {
        Box::new(index.fragment(id))
    } else {
        Box::new(index.rows())
    };
    Ok(q.page.collect(
        rows.filter(|r| {
            moof.is_none_or(|id| id == r.moof)
                && (!q.selection.constrained()
                    || r.frame
                        .and_then(|id| session.frame(id))
                        .is_some_and(|f| q.selection.matches(session, f)))
        })
        .map(|r| json!(r)),
    ))
}

pub fn timing(s: &AnalysisSession, f: &MediaFrame) -> Value {
    let time = s.frame_time(f.id);
    json!({"record":f.id,"track":f.track_id,
        "pts_us":Clock::Pts.read(s,f), "dts_us":Clock::Dts.read(s,f),
        "arrival_us":Clock::Arrival.read(s,f), "duration_ms":f.duration_ms,
        "clock":time.map(|t|json!({"domain":t.domain,"ticks":t.ticks,
            "elapsed_ticks":t.elapsed_ticks.to_string(),"numerator":t.numerator,"denominator":t.denominator}))})
}

#[derive(Default)]
struct RecordEvidence {
    rows: usize,
    incomplete: usize,
}

fn record_row(
    s: &AnalysisSession,
    f: &MediaFrame,
    select: &[String],
    evidence: &mut RecordEvidence,
) -> Value {
    if select.is_empty() {
        let mut row = json!({"record":f.id,"track":f.track_id,"type":f.kind.filter_name(),"codec":codec_name(&f.codec),
            "pts_us":Clock::Pts.read(s,f),"dts_us":Clock::Dts.read(s,f),
            "size":s.frame_byte_len(f.id), "packets":f.packet_ids.len(),"units":f.sub_units.len(),
            "has_issue":f.is_corrupted || s.has_actionable_frame_issue(f.id),"corrupted":f.is_corrupted});
        crate::output::visual_fields(&mut row, s, f.id);
        if let Some(events) = s.queries().delivery_events(f.id) {
            row["delivery_events"] = json!(events.iter().collect::<Vec<_>>());
        }
        if let Some(delivery) = add_rtp_record(&mut row, s, f.id) {
            evidence.rows += 1;
            if !delivery.has_complete_evidence(|original| s.rtp_parameter_delivery(original)) {
                evidence.incomplete += 1;
            }
        }
        return row;
    }
    let mut row = json!({"record":f.id});
    for field in select {
        let value = if let Some(path) = field.strip_prefix("syntax.") {
            match lookup_syntax(path, f, s) {
                SyntaxLookup::Ambiguous => Err("ambiguous"),
                SyntaxLookup::Missing => Err("missing"),
                SyntaxLookup::Value(FieldValue::Str(_)) => Err("redacted"),
                SyntaxLookup::Value(v) => Ok(v),
            }
        } else {
            FieldRegistry::builtin().eval(field, f, s).ok_or("missing")
        };
        row[field] = match value {
            Ok(FieldValue::Str(v)) => v.into(),
            Ok(FieldValue::Int(v)) => v.into(),
            Ok(FieldValue::Bool(v)) => v.into(),
            Err(status) => {
                row["field_status"][field] = status.into();
                Value::Null
            }
        };
    }
    row
}

/// Group adjacent picture records on each track. Keep a GOP intact if any
/// of its members matches, even if its index is reused after a new sequence.
fn gops<'a>(s: &'a AnalysisSession, filter: &'a Selection) -> impl Iterator<Item = Value> + 'a {
    s.tracks.iter().filter(|t| t.kind == TrackKind::Video && filter.track.is_none_or(|id|id==t.id.0))
        .flat_map(move |t| {
            let mut frames = s.track_frames(t.id).iter().filter_map(|id|s.frame(*id))
                .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)).peekable();
            std::iter::from_fn(move || loop {
                let first = frames.next()?;
                let mut count = 1;
                let mut last = first;
                let mut selected = filter.matches(s,first);
                while let Some(next) = frames.next_if(|f| f.gop_index==first.gop_index && f.kind!=FrameKind::VideoKey) {
                    count += 1;
                    last = next;
                    selected |= filter.matches(s, next);
                }
                if selected {
                    return Some(json!({"track":t.id,"gop":first.gop_index,"first_record":first.id,
                        "last_record":last.id,"records":count,"starts_with_key":first.kind==FrameKind::VideoKey,
                        "start_pts_us":Clock::Pts.read(s,first)}));
                }
            })
        })
}
