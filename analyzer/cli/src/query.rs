//! Indexed, read-only projections. Filtering precedes pagination. A record,
//! a reconstructed picture and a display event are independent identities.
use analyzer_core::{
    AnalysisSession, FieldRegistry, FieldValue, FilterExpr, FrameId, FrameKind, MediaFrame,
    RtpNegotiationId, TrackKind,
    presentation::{ActionKind, PictureOutput},
    schema::{SyntaxLookup, lookup_syntax},
};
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
#[serde(rename_all = "lowercase")]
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
            if matches!(q.entity, Entity::Pictures | Entity::Displays) {
                let track = q.selection.track.or_else(|| {
                    q.selection
                        .record
                        .and_then(|id| s.frame(FrameId(id)))
                        .map(|f| f.track_id.0)
                });
                if !s.tracks.iter().any(|t| {
                    track.is_none_or(|id| t.id.0 == id)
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
            Entity::Records => page.project(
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
            Entity::Pictures => page.collect(graph.pictures().iter().filter_map(|p| {
                let a = graph.action(p.producer)?;
                // A deferred first presentation belongs to this picture. A
                // later show-existing request does not change a hidden action.
                let display = if p.output == PictureOutput::Implicit {
                    graph.first_display_for_picture(p.id).map(|event| event.id)
                } else {
                    a.display
                };
                accept(a.record).then(|| json!({"picture":p.id.0,"action":a.id.0,"record":a.record,
                    "track":a.track,"config":a.configuration.map(|c|c.0),"unit_ids":a.units,
                    "display":display.map(|v| v.0),"output":p.output,"temporal":p.layer.map(|l|l.temporal),
                    "spatial":p.layer.map(|l|l.spatial)}))
            })),
            Entity::Displays => page.collect(graph.displays().iter().filter_map(|d| {
                let a = graph.action(d.trigger)?;
                let trigger = s.frame(a.record)?;
                // One trigger can release pictures with different composition times.
                let pts_us = s.display_time(d.id).and_then(|t| t.checked_micros());
                if !filter.matches_row(trigger, |clock| match clock {
                    Clock::Pts => pts_us,
                    Clock::Dts | Clock::Arrival => clock.read(s, trigger),
                }) {
                    return None;
                }
                let target = d.target.ok();
                let producer = target.and_then(|id|graph.picture(id)).and_then(|p|graph.action(p.producer));
                Some(json!({"display":d.id.0,"action":a.id.0,"record":a.record,
                    "track":a.track,"picture":target.map(|v|v.0),"origin_record":producer.map(|p|p.record),
                    "pts_us":pts_us,
                    "missing":d.target.err().map(|e|e.to_string())}))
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
