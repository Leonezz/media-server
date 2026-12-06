use std::{
    collections::HashMap,
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::field::{Field, Visit};

pub(super) fn now_unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(super) fn random_trace_id() -> String {
    let mut buf: [u8; 16] = rand::random();
    if buf.iter().all(|&b| b == 0) {
        buf[15] = 1;
    }
    bytes_to_hex(&buf)
}

pub(super) fn random_span_id() -> String {
    let mut buf: [u8; 8] = rand::random();
    if buf.iter().all(|&b| b == 0) {
        buf[7] = 1;
    }
    bytes_to_hex(&buf)
}

pub(super) fn deterministic_ids(seed: &str) -> (String, String) {
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let mut tid = [0u8; 16];
    let mut sid = [0u8; 8];
    tid.copy_from_slice(&digest[0..16]);
    sid.copy_from_slice(&digest[16..24]);
    if tid.iter().all(|&b| b == 0) {
        tid[15] = 1;
    }
    if sid.iter().all(|&b| b == 0) {
        sid[7] = 1;
    }
    (bytes_to_hex(&tid), bytes_to_hex(&sid))
}

pub(super) fn parse_w3c_traceparent(raw: &str) -> Option<(String, String)> {
    let parts: Vec<&str> = raw.trim().split('-').collect();
    if parts.len() != 4 {
        return None;
    }
    let tid = parts[1];
    let sid = parts[2];
    if tid.len() == 32
        && sid.len() == 16
        && tid.chars().all(|c| c.is_ascii_hexdigit())
        && sid.chars().all(|c| c.is_ascii_hexdigit())
        && !tid.chars().all(|c| c == '0')
        && !sid.chars().all(|c| c == '0')
    {
        Some((tid.to_ascii_lowercase(), sid.to_ascii_lowercase()))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub(super) enum AttrVal {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl AttrVal {
    pub(super) fn to_otlp_json(&self) -> Value {
        match self {
            Self::Str(s) => json!({ "stringValue": s }),
            Self::Int(n) => json!({ "intValue": n.to_string() }),
            Self::Float(f) => json!({ "doubleValue": f }),
            Self::Bool(b) => json!({ "boolValue": b }),
        }
    }
}

#[derive(Default)]
pub(super) struct FieldCollector {
    pub(super) attrs: HashMap<String, AttrVal>,
}

impl Visit for FieldCollector {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.attrs
            .insert(field.name().to_owned(), AttrVal::Int(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if value <= i64::MAX as u64 {
            self.attrs
                .insert(field.name().to_owned(), AttrVal::Int(value as i64));
        } else {
            self.attrs
                .insert(field.name().to_owned(), AttrVal::Str(value.to_string()));
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if value.is_finite() {
            self.attrs
                .insert(field.name().to_owned(), AttrVal::Float(value));
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.attrs
            .insert(field.name().to_owned(), AttrVal::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.attrs
            .insert(field.name().to_owned(), AttrVal::Str(value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.attrs
            .insert(field.name().to_owned(), AttrVal::Str(format!("{value:?}")));
    }
}

#[derive(Debug, Clone)]
pub(super) struct ExportSpanEvent {
    pub(super) time_unix_ns: u64,
    pub(super) name: String,
    pub(super) attrs: Vec<(String, AttrVal)>,
}

#[derive(Debug, Clone)]
pub(super) struct ExportSpan {
    pub(super) trace_id: String,
    pub(super) span_id: String,
    pub(super) parent_span_id: Option<String>,
    pub(super) name: String,
    pub(super) kind: u8,
    pub(super) start_unix_ns: u64,
    pub(super) end_unix_ns: u64,
    pub(super) is_error: bool,
    pub(super) attrs: Vec<(String, AttrVal)>,
    pub(super) events: Vec<ExportSpanEvent>,
}

impl ExportSpan {
    pub(super) fn to_otlp_json(&self) -> Value {
        let attributes: Vec<Value> = self
            .attrs
            .iter()
            .map(|(k, v)| json!({ "key": k, "value": v.to_otlp_json() }))
            .collect();

        let events: Vec<Value> = self
            .events
            .iter()
            .map(|ev| {
                let ev_attrs: Vec<Value> = ev
                    .attrs
                    .iter()
                    .map(|(k, v)| json!({ "key": k, "value": v.to_otlp_json() }))
                    .collect();
                json!({
                    "timeUnixNano": ev.time_unix_ns.to_string(),
                    "name": ev.name,
                    "attributes": ev_attrs,
                })
            })
            .collect();

        let mut obj = serde_json::Map::new();
        obj.insert("traceId".to_owned(), Value::String(self.trace_id.clone()));
        obj.insert("spanId".to_owned(), Value::String(self.span_id.clone()));
        if let Some(ref p) = self.parent_span_id
            && !p.is_empty()
        {
            obj.insert("parentSpanId".to_owned(), Value::String(p.clone()));
        }
        obj.insert("name".to_owned(), Value::String(self.name.clone()));
        obj.insert("kind".to_owned(), Value::Number(self.kind.into()));
        obj.insert(
            "startTimeUnixNano".to_owned(),
            Value::String(self.start_unix_ns.to_string()),
        );
        obj.insert(
            "endTimeUnixNano".to_owned(),
            Value::String(self.end_unix_ns.max(self.start_unix_ns + 1000).to_string()),
        );
        obj.insert("attributes".to_owned(), Value::Array(attributes));
        obj.insert("events".to_owned(), Value::Array(events));
        obj.insert(
            "status".to_owned(),
            json!({ "code": if self.is_error { 2 } else { 1 } }),
        );
        Value::Object(obj)
    }
}

#[derive(Debug)]
pub(super) struct TrackedSpan {
    pub(super) trace_id: String,
    pub(super) span_id: String,
    pub(super) parent_span_id: Option<String>,
    pub(super) name: String,
    pub(super) kind: u8,
    pub(super) start_unix_ns: u64,
    pub(super) is_error: bool,
    pub(super) attrs: HashMap<String, AttrVal>,
    pub(super) events: Vec<ExportSpanEvent>,
}

#[derive(Debug, Clone)]
pub(super) struct StreamTraceState {
    pub(super) epoch: u64,
    pub(super) trace_id: String,
    pub(super) root_span_id: String,
    pub(super) updated_ns: u64,
}
