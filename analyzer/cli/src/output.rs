//! One versioned result per operation. A paged result can be complete for
//! its requested window even when there are more rows to request.
use std::io::Write;

use analyzer_core::AnalysisSession;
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

#[derive(Serialize)]
pub struct Report {
    pub schema: String,
    pub status: &'static str,
    pub source: Value,
    pub selection: Value,
    pub data: Value,
    pub coverage: Value,
    pub diagnostics: Vec<Value>,
}

pub fn source(s: &AnalysisSession) -> Value {
    json!({"name":s.name,"revision":s.revision,"format":s.format})
}

impl Report {
    pub fn new(
        command: &str,
        session: Option<&AnalysisSession>,
        selection: Value,
        data: Value,
    ) -> Self {
        Self {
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
                    self.source["left"]["name"].as_str(),
                    self.source["right"]["name"].as_str(),
                ) {
                    writeln!(
                        out,
                        "{}  {} ↔ {}  {}",
                        self.schema,
                        left.escape_default(),
                        right.escape_default(),
                        self.status
                    )?;
                } else if let Some(source) = self.source["name"].as_str() {
                    writeln!(
                        out,
                        "{}  {}  {}",
                        self.schema,
                        source.escape_default(),
                        self.status
                    )?;
                }
                print_fields(out, &self.data, 0)?;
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

fn print_fields(out: &mut impl Write, value: &Value, indent: usize) -> std::io::Result<()> {
    match value {
        Value::Object(fields) => {
            for (key, value) in fields {
                if value.is_null() {
                    continue;
                }
                write!(out, "{:indent$}{key}", "")?;
                if value.is_object() || value.is_array() {
                    writeln!(out)?;
                    print_fields(out, value, indent + 2)?;
                } else {
                    writeln!(out, "  {value}")?;
                }
            }
        }
        Value::Array(rows) => {
            for row in rows {
                write!(out, "{:indent$}", "")?;
                if let Some(fields) = row.as_object() {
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
