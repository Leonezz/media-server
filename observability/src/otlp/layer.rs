use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::mpsc;
use tracing::{
    Event, Level, Subscriber,
    span::{Attributes, Id, Record},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};
use url::Url;

use crate::event_layer::EVENT_TARGET;

use super::{
    OtlpConfig,
    exporter::run_otlp_flusher,
    model::{
        AttrVal, ExportSpan, ExportSpanEvent, FieldCollector, StreamTraceState, TrackedSpan,
        deterministic_ids, now_unix_ns, parse_w3c_traceparent, random_span_id, random_trace_id,
    },
};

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
            let (tid, sid) = deterministic_ids(&format!("yams-stream:{stream}:{}", existing.epoch));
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
            let (tid, rsid) = Self::resolve_stream_trace(inner, stream_key, false, now_unix_ns());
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
        };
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
