//! One versioned result per operation. A paged result can be complete for
//! its requested window even when there are more rows to request.
use std::io::Write;

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::{Movie, MovieInventory};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::{Value, json};

use crate::ProbeError;

#[derive(Debug, Clone, Copy, Default, ValueEnum, PartialEq, Eq)]
pub enum Format {
    #[default]
    Text,
    Json,
    Ndjson,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextLayout {
    Compact,
    Nested,
}

#[derive(Serialize)]
pub struct Report {
    #[serde(skip)]
    text_layout: TextLayout,
    pub schema: String,
    pub status: &'static str,
    pub source: Value,
    pub selection: Value,
    pub data: Value,
    pub coverage: Value,
    pub diagnostics: Vec<Value>,
}

pub(super) fn vvc_operating_point(point: analyzer_inputs::VvcOperatingPoint) -> Value {
    json!({"ols_index":point.ols_index(), "highest_tid":point.highest_tid()})
}

/// The mapping belongs to a sample, even if a later packet triggers its display.
/// Preserve the stored rational terms and one-based index in the selected table.
pub(super) fn mp4_visual_groups(s: &AnalysisSession, id: FrameId) -> Option<Value> {
    s.mp4_record(id)?.clock()?;
    let track = s.frame(id)?.track_id;
    let groups = s.mp4_visual_groups(id);
    let conflict = s.mp4_visual_group_conflict(track);
    let alpha_issue = s
        .mp4_av2_alpha(track)
        .and_then(|link| link.visual_issue(id));
    if groups.is_none() && conflict.is_none() && alpha_issue.is_none() {
        return None;
    }
    let mut visual = json!({"record":id});
    if let Some(g) = groups {
        if let Some(p) = g.pixel_aspect_ratio {
            visual["pasr"] = json!({"fragment_local":p.fragment_local, "index":p.index,
                "h_spacing":p.entry.h_spacing, "v_spacing":p.entry.v_spacing});
        }
        if let Some(c) = g.clean_aperture {
            let a = c.entry;
            visual["casg"] = json!({"fragment_local":c.fragment_local, "index":c.index,
                "width":[a.clean_aperture_width_n,a.clean_aperture_width_d],
                "height":[a.clean_aperture_height_n,a.clean_aperture_height_d],
                "horizontal_offset":[a.horiz_off_n,a.horiz_off_d],
                "vertical_offset":[a.vert_off_n,a.vert_off_d]});
        }
        if let Some(kind) = g.unsupported {
            visual["unsupported"] = kind.to_string().into();
        }
    }
    if let Some(kind) = conflict {
        visual["track_conflict"] = kind.to_string().into();
    }
    if let Some((source, kind)) = alpha_issue {
        visual["alpha_issue"] = json!({"record":source,"group":kind.to_string()});
    }
    Some(visual)
}

pub(super) fn visual_fields(row: &mut Value, s: &AnalysisSession, record: FrameId) {
    if let Some(groups) = mp4_visual_groups(s, record) {
        row["mp4_visual_groups"] = groups;
    }
}

pub fn source(s: &AnalysisSession) -> Value {
    let mut value = json!({"name":s.name,"revision":s.revision,"format":s.format});
    if let Some(live_source) = s.summary.live_source {
        value["live_source"] = json!(live_source);
    }
    if let Some(index) = analyzer_inputs::ingest::elementary::assemblies(s) {
        if let Some(point) = index.requested_vvc_operating_point() {
            value["vvc_operating_point"] = vvc_operating_point(point);
        }
        if let Some(point) = index.requested_av2_operating_point() {
            value["av2_operating_point"] = json!({
                "xlayer_id": point.xlayer_id(), "ops_id": point.ops_id(), "op_index": point.op_index()
            });
        }
        if index.av2_complete_stream() {
            value["av2_complete_stream"] = true.into();
        }
    }
    value
}

/// Ordinary display rows keep their original schema. An end-of-stream
/// anchor is only a navigation target, not a coded release instruction.
pub(super) fn display_release(
    value: &mut Value,
    s: &AnalysisSession,
    id: analyzer_core::presentation::DisplayEventId,
) {
    if let Some(event) = s.presentation().display(id)
        && event.release == analyzer_core::presentation::DisplayRelease::EndOfBitstream
    {
        value["release"] = json!(event.release);
    }
}

fn source_label(value: &Value) -> Option<String> {
    let name = value["name"].as_str()?.escape_default();
    let av2 = &value["av2_operating_point"];
    if let (Some(x), Some(set), Some(index)) = (
        av2["xlayer_id"].as_u64(),
        av2["ops_id"].as_u64(),
        av2["op_index"].as_u64(),
    ) {
        let end = if value["av2_complete_stream"] == true {
            " complete stream"
        } else {
            ""
        };
        return Some(format!("{name} [AV2 {x}:{set}:{index}{end}]"));
    }
    if value["av2_complete_stream"] == true {
        return Some(format!("{name} [AV2 complete stream]"));
    }
    let point = &value["vvc_operating_point"];
    Some(
        match (point["ols_index"].as_u64(), point["highest_tid"].as_u64()) {
            (Some(ols), Some(tid)) => format!("{name} [OLS {ols} / HTID {tid}]"),
            _ => name.to_string(),
        },
    )
}

impl Report {
    pub fn new(
        command: &str,
        session: Option<&AnalysisSession>,
        selection: Value,
        data: Value,
    ) -> Self {
        Self {
            text_layout: TextLayout::Compact,
            schema: format!("yams.{command}.v1"),
            status: "ok",
            source: session.map_or(Value::Null, source),
            selection,
            data,
            coverage: json!({"complete": true}),
            diagnostics: Vec::new(),
        }
    }

    pub fn partial(&mut self, diagnostic: Value) {
        self.status = "partial";
        self.coverage["complete"] = false.into();
        self.diagnostics.push(diagnostic);
    }

    pub fn include_evidence_context(&mut self, session: &AnalysisSession) {
        self.text_layout = TextLayout::Nested;
        self.source["snapshot"] = json!(session.snapshot_ref());
        self.source["analyzer_version"] = env!("CARGO_PKG_VERSION").into();
        if let Some(boundary) = session.capture {
            self.source["capture"] = json!(boundary);
        }
    }

    pub fn write(
        &self,
        out: &mut impl Write,
        format: Format,
        require_complete: bool,
    ) -> Result<(), ProbeError> {
        match format {
            Format::Json => writeln!(out, "{}", serde_json::to_string(self)?)?,
            Format::Ndjson => {
                if let Some(rows) = self.data.get("rows").and_then(Value::as_array) {
                    for row in rows {
                        writeln!(
                            out,
                            "{}",
                            json!({"event":"row", "schema":self.schema,"data":row})
                        )?;
                    }
                    let metadata = self
                        .data
                        .as_object()
                        .into_iter()
                        .flatten()
                        .filter(|(k, _)| !matches!(k.as_str(), "rows" | "next_cursor"))
                        .collect::<std::collections::BTreeMap<_, _>>();
                    writeln!(
                        out,
                        "{}",
                        json!({
                            "event":"end", "metadata":metadata, "schema":self.schema, "status":self.status,
                            "source":self.source, "selection":self.selection,
                            "count":rows.len(), "next_cursor":self.data["next_cursor"],
                            "coverage":self.coverage, "diagnostics": self.diagnostics,
                        })
                    )?;
                } else {
                    writeln!(out, "{}", serde_json::to_string(self)?)?;
                }
            }
            Format::Text => {
                if let (Some(left), Some(right)) = (
                    source_label(&self.source["left"]),
                    source_label(&self.source["right"]),
                ) {
                    writeln!(
                        out,
                        "{}  {} ↔ {}  {}",
                        self.schema, left, right, self.status
                    )?;
                } else if let Some(source) = source_label(&self.source) {
                    writeln!(out, "{}  {}  {}", self.schema, source, self.status)?;
                }
                if let Some(groups) = self.selection.get("mp4_visual_groups") {
                    writeln!(out, "MP4 visual groups {groups}")?;
                }
                print_fields(out, &self.data, 0, self.text_layout)?;
                for diagnostic in &self.diagnostics {
                    writeln!(out, "  ! {diagnostic}")?;
                }
            }
        }
        out.flush()?;
        if require_complete && self.status == "partial" {
            return Err(ProbeError::Incomplete);
        }
        Ok(())
    }
}

fn print_fields(
    out: &mut impl Write,
    value: &Value,
    indent: usize,
    layout: TextLayout,
) -> std::io::Result<()> {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if value.is_null() {
                    continue;
                }
                write!(out, "{:indent$}{key}", "")?;
                let scalar_list = layout == TextLayout::Nested
                    && value
                        .as_array()
                        .is_some_and(|items| items.iter().all(|v| !v.is_object() && !v.is_array()));
                if !scalar_list && (value.is_object() || value.is_array()) {
                    writeln!(out)?;
                    print_fields(out, value, indent + 2, layout)?;
                } else {
                    writeln!(out, "  {value}")?;
                }
            }
        }
        Value::Array(rows) => {
            for (index, row) in rows.iter().enumerate() {
                write!(out, "{:indent$}", "")?;
                if layout == TextLayout::Nested && (row.is_object() || row.is_array()) {
                    writeln!(out, "[{index}]")?;
                    print_fields(out, row, indent + 2, layout)?;
                } else if let Some(fields) = row.as_object() {
                    for (key, value) in fields.iter().filter(|(_, v)| !v.is_null()) {
                        write!(out, "{key}={value}  ")?;
                    }
                    writeln!(out)?;
                } else {
                    writeln!(out, "{row}")?;
                }
            }
        }
        value => writeln!(out, "{:indent$}{value}", "")?,
    }
    Ok(())
}
