//! Optional compile-time OpenTelemetry OTLP/HTTP v1 JSON trace exporter (`--features otlp`).
//!
//! Design goals:
//! - **Zero business-crate changes**: attaches as a `tracing_subscriber::Layer`.
//! - **Zero heavy gRPC/tonic bloat**: batches spans asynchronously over non-blocking HTTP/1.1 JSON
//!   (`POST /v1/traces`) compatible with Jaeger (`:4318`), Grafana Tempo, OTel Collector & SigNoz.
//! - **Correlated media lifecycle traces**: groups `obs_event!` signaling/media events belonging to
//!   the same `app/stream` or `session_id` under a shared W3C `traceId` alongside explicit HTTP/RPC spans.

use serde::{Deserialize, Serialize};

pub fn normalize_otlp_traces_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "http://127.0.0.1:4318/v1/traces".to_owned();
    }
    let b = trimmed.trim_end_matches('/');
    if b.ends_with("/v1/traces") {
        return b.to_owned();
    }
    let has_custom_path = b
        .find("://")
        .map(|idx| b[idx + 3..].contains('/'))
        .unwrap_or_else(|| b.contains('/'));
    if !has_custom_path {
        format!("{b}/v1/traces")
    } else {
        b.to_owned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtlpConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub service_name: String,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "http://127.0.0.1:4318/v1/traces".to_owned(),
            service_name: "yam_server".to_owned(),
        }
    }
}

impl OtlpConfig {
    pub fn new(
        enabled: bool,
        endpoint: impl Into<String>,
        service_name: impl Into<String>,
    ) -> Self {
        let ep = endpoint.into();
        let svc = service_name.into();
        Self {
            enabled,
            endpoint: normalize_otlp_traces_endpoint(&ep),
            service_name: if svc.trim().is_empty() {
                "yam_server".to_owned()
            } else {
                svc
            },
        }
    }

    pub fn from_env() -> Self {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .map(|raw| normalize_otlp_traces_endpoint(&raw))
            .unwrap_or_else(|| "http://127.0.0.1:4318/v1/traces".to_owned());

        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "yam_server".to_owned());

        let enabled = std::env::var("OTEL_SDK_DISABLED")
            .map(|v| !v.eq_ignore_ascii_case("true") && v != "1")
            .unwrap_or(true);

        Self {
            enabled,
            endpoint,
            service_name,
        }
    }
}

// ============================================================================
// Enabled OTLP Exporter (`#[cfg(feature = "otlp")]`)
// ============================================================================
#[cfg(feature = "otlp")]
mod imp {
    use std::{
        collections::HashMap,
        fmt,
        sync::{Arc, Mutex},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        sync::mpsc,
    };
    use tracing::{
        Event, Level, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };
    use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};
    use url::Url;

    use crate::event_layer::EVENT_TARGET;

    use super::OtlpConfig;

    fn now_unix_ns() -> u64 {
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

    fn random_trace_id() -> String {
        let mut buf: [u8; 16] = rand::random();
        if buf.iter().all(|&b| b == 0) {
            buf[15] = 1;
        }
        bytes_to_hex(&buf)
    }

    fn random_span_id() -> String {
        let mut buf: [u8; 8] = rand::random();
        if buf.iter().all(|&b| b == 0) {
            buf[7] = 1;
        }
        bytes_to_hex(&buf)
    }

    fn deterministic_ids(seed: &str) -> (String, String) {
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

    fn parse_w3c_traceparent(raw: &str) -> Option<(String, String)> {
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
    enum AttrVal {
        Str(String),
        Int(i64),
        Float(f64),
        Bool(bool),
    }

    impl AttrVal {
        fn to_otlp_json(&self) -> Value {
            match self {
                Self::Str(s) => json!({ "stringValue": s }),
                Self::Int(n) => json!({ "intValue": n.to_string() }),
                Self::Float(f) => json!({ "doubleValue": f }),
                Self::Bool(b) => json!({ "boolValue": b }),
            }
        }
    }

    #[derive(Default)]
    struct FieldCollector {
        attrs: HashMap<String, AttrVal>,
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
    struct ExportSpanEvent {
        time_unix_ns: u64,
        name: String,
        attrs: Vec<(String, AttrVal)>,
    }

    #[derive(Debug, Clone)]
    struct ExportSpan {
        trace_id: String,
        span_id: String,
        parent_span_id: Option<String>,
        name: String,
        kind: u8,
        start_unix_ns: u64,
        end_unix_ns: u64,
        is_error: bool,
        attrs: Vec<(String, AttrVal)>,
        events: Vec<ExportSpanEvent>,
    }

    impl ExportSpan {
        fn to_otlp_json(&self) -> Value {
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
    struct TrackedSpan {
        trace_id: String,
        span_id: String,
        parent_span_id: Option<String>,
        name: String,
        kind: u8,
        start_unix_ns: u64,
        is_error: bool,
        attrs: HashMap<String, AttrVal>,
        events: Vec<ExportSpanEvent>,
    }

    #[derive(Debug, Clone)]
    struct StreamTraceState {
        epoch: u64,
        trace_id: String,
        root_span_id: String,
        updated_ns: u64,
    }

    #[derive(Debug)]
    struct OtlpInner {
        tx: mpsc::Sender<ExportSpan>,
        stream_traces: Mutex<HashMap<String, StreamTraceState>>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct OtlpTraceLayer {
        inner: Option<Arc<OtlpInner>>,
    }

    impl OtlpTraceLayer {
        pub fn new(config: OtlpConfig) -> Self {
            if !config.enabled {
                return Self { inner: None };
            }
            let Ok(parsed_url) = Url::parse(&config.endpoint) else {
                eprintln!(
                    "warning: invalid OTLP endpoint URL '{}', OTLP disabled",
                    config.endpoint
                );
                return Self { inner: None };
            };
            if tokio::runtime::Handle::try_current().is_err() {
                return Self { inner: None };
            }

            let (tx, rx) = mpsc::channel::<ExportSpan>(2048);
            tokio::spawn(run_otlp_flusher(parsed_url, config.service_name, rx));

            Self {
                inner: Some(Arc::new(OtlpInner {
                    tx,
                    stream_traces: Mutex::new(HashMap::new()),
                })),
            }
        }

        fn resolve_stream_trace(
            inner: &OtlpInner,
            stream: &str,
            is_publish_start: bool,
            now_ns: u64,
        ) -> (String, String) {
            let Ok(mut map) = inner.stream_traces.lock() else {
                return deterministic_ids(stream);
            };
            if map.len() > 1024 {
                map.retain(|_, v| now_ns.saturating_sub(v.updated_ns) < 3_600_000_000_000);
            }

            if let Some(existing) = map.get_mut(stream) {
                let age_ns = now_ns.saturating_sub(existing.updated_ns);
                if !is_publish_start || age_ns < 2_000_000_000 {
                    existing.updated_ns = now_ns;
                    return (existing.trace_id.clone(), existing.root_span_id.clone());
                }
                existing.epoch += 1;
                let (tid, sid) =
                    deterministic_ids(&format!("yams-stream:{stream}:{}", existing.epoch));
                existing.trace_id = tid.clone();
                existing.root_span_id = sid.clone();
                existing.updated_ns = now_ns;
                let _ = inner.tx.try_send(ExportSpan {
                    trace_id: tid.clone(),
                    span_id: sid.clone(),
                    parent_span_id: None,
                    name: format!("stream.session [{stream}]"),
                    kind: 2,
                    start_unix_ns: now_ns,
                    end_unix_ns: now_ns + 500_000,
                    is_error: false,
                    attrs: vec![("stream".to_owned(), AttrVal::Str(stream.to_owned()))],
                    events: Vec::new(),
                });
                return (tid, sid);
            }

            let epoch = now_ns / 1_000_000_000;
            let (tid, sid) = deterministic_ids(&format!("yams-stream:{stream}:{epoch}"));
            map.insert(
                stream.to_owned(),
                StreamTraceState {
                    epoch,
                    trace_id: tid.clone(),
                    root_span_id: sid.clone(),
                    updated_ns: now_ns,
                },
            );
            let _ = inner.tx.try_send(ExportSpan {
                trace_id: tid.clone(),
                span_id: sid.clone(),
                parent_span_id: None,
                name: format!("stream.session [{stream}]"),
                kind: 2,
                start_unix_ns: now_ns,
                end_unix_ns: now_ns + 500_000,
                is_error: false,
                attrs: vec![("stream".to_owned(), AttrVal::Str(stream.to_owned()))],
                events: Vec::new(),
            });
            (tid, sid)
        }
    }

    fn is_tracked_span_target(target: &str) -> bool {
        target.starts_with("yams")
            || target.starts_with("yam_server")
            || target.starts_with("http_server")
            || target.starts_with("webrtc")
            || target.starts_with("rtmp")
            || target.starts_with("rtsp")
            || target.starts_with("rtp")
            || target.starts_with("stream_center")
            || target.starts_with("stun")
            || target.starts_with("turn")
            || target.starts_with("observability")
    }

    impl<S> Layer<S> for OtlpTraceLayer
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
            let Some(ref inner) = self.inner else {
                return;
            };
            let meta = attrs.metadata();
            // Skip per-frame/per-packet DEBUG/TRACE hot-loop spans (e.g. GOP frame append)
            if *meta.level() > Level::INFO || !is_tracked_span_target(meta.target()) {
                return;
            }
            let Some(span) = ctx.span(id) else {
                return;
            };

            let mut collector = FieldCollector::default();
            attrs.record(&mut collector);

            let mut inherited_trace_id = None;
            let mut parent_span_id = None;

            if let Some(AttrVal::Str(tp)) = collector.attrs.get("traceparent")
                && let Some((tid, psid)) = parse_w3c_traceparent(tp)
            {
                inherited_trace_id = Some(tid);
                parent_span_id = Some(psid);
            }

            if inherited_trace_id.is_none()
                && let Some(parent) = span.parent()
                && let Some(p_ext) = parent.extensions().get::<TrackedSpan>()
            {
                inherited_trace_id = Some(p_ext.trace_id.clone());
                parent_span_id = Some(p_ext.span_id.clone());
            }

            if inherited_trace_id.is_none()
                && let Some(AttrVal::Str(stream_key)) = collector.attrs.get("stream")
                && !stream_key.is_empty()
            {
                let (tid, rsid) =
                    Self::resolve_stream_trace(inner, stream_key, false, now_unix_ns());
                inherited_trace_id = Some(tid);
                parent_span_id = Some(rsid);
            }

            let span_name = collector
                .attrs
                .get("otel.name")
                .and_then(|v| match v {
                    AttrVal::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| meta.name().to_owned());

            collector.attrs.insert(
                "code.namespace".to_owned(),
                AttrVal::Str(meta.target().to_owned()),
            );

            span.extensions_mut().insert(TrackedSpan {
                trace_id: inherited_trace_id.unwrap_or_else(random_trace_id),
                span_id: random_span_id(),
                parent_span_id,
                name: span_name,
                kind: 2,
                start_unix_ns: now_unix_ns(),
                is_error: *meta.level() == Level::ERROR,
                attrs: collector.attrs,
                events: Vec::new(),
            });
        }

        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
            if self.inner.is_none() {
                return;
            }
            let Some(span) = ctx.span(id) else {
                return;
            };
            let mut ext = span.extensions_mut();
            let Some(tracked) = ext.get_mut::<TrackedSpan>() else {
                return;
            };
            let mut collector = FieldCollector::default();
            values.record(&mut collector);
            if let Some(AttrVal::Int(code)) = collector.attrs.get("http.status_code")
                && *code >= 500
            {
                tracked.is_error = true;
            }
            tracked.attrs.extend(collector.attrs);
        }

        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
            let Some(ref inner) = self.inner else {
                return;
            };
            let meta = event.metadata();
            let end_ns = now_unix_ns();

            if meta.target() == EVENT_TARGET {
                let mut collector = FieldCollector::default();
                event.record(&mut collector);

                let domain = match collector.attrs.get("domain") {
                    Some(AttrVal::Str(s)) => s.clone(),
                    _ => "yams".to_owned(),
                };
                let kind = match collector.attrs.get("kind") {
                    Some(AttrVal::Str(s)) => s.clone(),
                    _ => meta.name().to_owned(),
                };
                let stream_opt = match collector.attrs.get("stream") {
                    Some(AttrVal::Str(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };
                let node_opt = match collector.attrs.get("node") {
                    Some(AttrVal::Str(s)) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                };

                // Extract optional real duration from handshake_ms / bind_latency_ms / duration_ms
                let dur_ms = [
                    "handshake_ms",
                    "bind_latency_ms",
                    "duration_ms",
                    "latency_ms",
                ]
                .iter()
                .find_map(|k| match collector.attrs.get(*k) {
                    Some(AttrVal::Float(v)) if *v > 0.0 => Some(*v),
                    Some(AttrVal::Int(v)) if *v > 0 => Some(*v as f64),
                    _ => None,
                });
                let span_dur_ns = dur_ms
                    .map(|ms| (ms * 1_000_000.0) as u64)
                    .unwrap_or(350_000)
                    .max(200_000);
                let start_ns = end_ns.saturating_sub(span_dur_ns);

                // Resolve enclosing span -> stream trace -> node trace -> standalone trace
                let mut enclosing_ids = None;
                if let Some(cur_span) = ctx.lookup_current() {
                    let mut cursor = Some(cur_span);
                    while let Some(s) = cursor {
                        if let Some(t) = s.extensions().get::<TrackedSpan>() {
                            enclosing_ids = Some((t.trace_id.clone(), Some(t.span_id.clone())));
                            break;
                        }
                        cursor = s.parent();
                    }
                }

                let is_pub_start = kind == "stream.published" || kind == "rtmp.publish_started";
                let (trace_id, parent_span_id) = if let Some(ids) = enclosing_ids {
                    ids
                } else if let Some(ref st) = stream_opt {
                    let (tid, rsid) = Self::resolve_stream_trace(inner, st, is_pub_start, start_ns);
                    (tid, Some(rsid))
                } else if let Some(ref nd) = node_opt {
                    let (tid, _) = deterministic_ids(&format!("yams-node:{nd}"));
                    (tid, None)
                } else {
                    (random_trace_id(), None)
                };

                let span_name = if kind.contains('.') {
                    kind.clone()
                } else {
                    format!("{domain}.{kind}")
                };

                let mut attrs_vec: Vec<(String, AttrVal)> = collector.attrs.into_iter().collect();
                attrs_vec.push((
                    "event.severity".to_owned(),
                    AttrVal::Str(meta.level().as_str().to_ascii_lowercase()),
                ));

                let _ = inner.tx.try_send(ExportSpan {
                    trace_id,
                    span_id: random_span_id(),
                    parent_span_id,
                    name: span_name,
                    kind: 1,
                    start_unix_ns: start_ns,
                    end_unix_ns: end_ns,
                    is_error: *meta.level() == Level::ERROR,
                    attrs: attrs_vec,
                    events: Vec::new(),
                });
                return;
            }

            // Attach regular warn/error/info events inside an active TrackedSpan as Span Events
            if let Some(cur_span) = ctx.lookup_current()
                && let Some(tracked) = cur_span.extensions_mut().get_mut::<TrackedSpan>()
                && tracked.events.len() < 32
            {
                let mut collector = FieldCollector::default();
                event.record(&mut collector);
                if *meta.level() == Level::ERROR {
                    tracked.is_error = true;
                }
                tracked.events.push(ExportSpanEvent {
                    time_unix_ns: end_ns,
                    name: collector
                        .attrs
                        .get("message")
                        .and_then(|v| match v {
                            AttrVal::Str(s) => Some(s.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| meta.name().to_owned()),
                    attrs: collector.attrs.into_iter().collect(),
                });
            }
        }

        fn on_close(&self, id: Id, ctx: Context<'_, S>) {
            let Some(ref inner) = self.inner else {
                return;
            };
            let Some(span) = ctx.span(&id) else {
                return;
            };
            let Some(tracked) = span.extensions_mut().remove::<TrackedSpan>() else {
                return;
            };
            let end_ns = now_unix_ns();
            let _ = inner.tx.try_send(ExportSpan {
                trace_id: tracked.trace_id,
                span_id: tracked.span_id,
                parent_span_id: tracked.parent_span_id,
                name: tracked.name,
                kind: tracked.kind,
                start_unix_ns: tracked.start_unix_ns,
                end_unix_ns: end_ns.max(tracked.start_unix_ns + 1000),
                is_error: tracked.is_error,
                attrs: tracked.attrs.into_iter().collect(),
                events: tracked.events,
            });
        }
    }

    async fn run_otlp_flusher(
        endpoint: Url,
        service_name: String,
        mut rx: mpsc::Receiver<ExportSpan>,
    ) {
        let host = endpoint.host_str().unwrap_or("127.0.0.1").to_owned();
        let port = endpoint.port_or_known_default().unwrap_or(4318);
        let path = if endpoint.path().is_empty() {
            "/v1/traces".to_owned()
        } else {
            match endpoint.query() {
                Some(q) => format!("{}?{q}", endpoint.path()),
                None => endpoint.path().to_owned(),
            }
        };

        let mut batch: Vec<ExportSpan> = Vec::with_capacity(64);
        let mut ticker = tokio::time::interval(Duration::from_millis(400));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                maybe_span = rx.recv() => {
                    match maybe_span {
                        Some(sp) => {
                            batch.push(sp);
                            if batch.len() >= 64 {
                                let to_send = std::mem::take(&mut batch);
                                let _ = post_otlp_batch(&host, port, &path, &service_name, &to_send).await;
                            }
                        }
                        None => {
                            if !batch.is_empty() {
                                let _ = post_otlp_batch(&host, port, &path, &service_name, &batch).await;
                            }
                            break;
                        }
                    }
                }
                _ = ticker.tick() => {
                    if !batch.is_empty() {
                        let to_send = std::mem::take(&mut batch);
                        let _ = post_otlp_batch(&host, port, &path, &service_name, &to_send).await;
                    }
                }
            }
        }
    }

    async fn post_otlp_batch(
        host: &str,
        port: u16,
        path: &str,
        service_name: &str,
        spans: &[ExportSpan],
    ) -> std::io::Result<()> {
        let span_vals: Vec<Value> = spans.iter().map(ExportSpan::to_otlp_json).collect();
        let payload = json!({
            "resourceSpans": [
                {
                    "resource": {
                        "attributes": [
                            {
                                "key": "service.name",
                                "value": { "stringValue": service_name }
                            },
                            {
                                "key": "service.version",
                                "value": { "stringValue": env!("CARGO_PKG_VERSION") }
                            },
                            {
                                "key": "telemetry.sdk.language",
                                "value": { "stringValue": "rust" }
                            }
                        ]
                    },
                    "scopeSpans": [
                        {
                            "scope": {
                                "name": "yams.observability",
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "spans": span_vals
                        }
                    ]
                }
            ]
        });

        let body = serde_json::to_vec(&payload)?;
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );

        let connect_fut = TcpStream::connect((host, port));
        let mut stream = tokio::time::timeout(Duration::from_millis(1500), connect_fut)
            .await
            .map_err(std::io::Error::other)??;

        let _ = tokio::time::timeout(Duration::from_millis(1500), async {
            stream.write_all(req.as_bytes()).await?;
            stream.write_all(&body).await?;
            let mut resp_buf = [0u8; 256];
            let _ = stream.read(&mut resp_buf).await;
            Ok::<(), std::io::Error>(())
        })
        .await;

        Ok(())
    }
}

// ============================================================================
// Disabled No-Op OTLP Layer (`#[cfg(not(feature = "otlp"))]`)
// ============================================================================
#[cfg(not(feature = "otlp"))]
mod imp {
    use super::OtlpConfig;

    #[derive(Debug, Clone, Copy, Default)]
    pub struct OtlpTraceLayer;

    impl OtlpTraceLayer {
        pub fn new(_config: OtlpConfig) -> Self {
            Self
        }
    }

    #[cfg(feature = "enabled")]
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for OtlpTraceLayer {}
}

pub use imp::OtlpTraceLayer;
