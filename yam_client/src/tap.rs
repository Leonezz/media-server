use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{HttpBodyKind, NoopTap, TapEvent, WireTap};
use serde::Serialize;

use crate::errors::ClientResult;

#[derive(Debug, Serialize)]
struct TapRecord {
    unix_ms: u64,
    elapsed_ms: u64,
    event: String,
}

#[derive(Clone)]
pub struct JsonlTap {
    start: Instant,
    writer: Arc<Mutex<BufWriter<File>>>,
}

impl JsonlTap {
    pub fn open(path: &Path) -> ClientResult<Self> {
        let file = File::create(path)?;
        Ok(Self {
            start: Instant::now(),
            writer: Arc::new(Mutex::new(BufWriter::new(file))),
        })
    }

    pub fn flush(&self) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.flush();
        }
    }
}

impl WireTap for JsonlTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let elapsed_ms = now.saturating_duration_since(self.start).as_millis() as u64;
        let rec = TapRecord {
            unix_ms,
            elapsed_ms,
            event: format!("{event:?}"),
        };
        if let Ok(line) = serde_json::to_string(&rec)
            && let Ok(mut w) = self.writer.lock()
        {
            let _ = writeln!(w, "{line}");
        }
    }

    fn on_http_body(&mut self, _now: Instant, _kind: HttpBodyKind, _raw: Bytes) {}
}

#[derive(Clone)]
pub enum ClientTap {
    Noop(NoopTap),
    Jsonl(JsonlTap),
}

impl Default for ClientTap {
    fn default() -> Self {
        Self::Noop(NoopTap)
    }
}

impl ClientTap {
    pub fn from_path(path: Option<&Path>) -> ClientResult<Self> {
        match path {
            Some(p) => Ok(Self::Jsonl(JsonlTap::open(p)?)),
            None => Ok(Self::Noop(NoopTap)),
        }
    }

    pub fn flush(&self) {
        if let Self::Jsonl(t) = self {
            t.flush();
        }
    }
}

impl WireTap for ClientTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if let Self::Jsonl(t) = self {
            t.on_event(now, event);
        }
    }

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if let Self::Jsonl(t) = self {
            t.on_http_body(now, kind, raw);
        }
    }
}
