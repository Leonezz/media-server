use std::{
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{HttpBodyKind, NoopTap, TapEvent, WireTap};
use serde::Serialize;
use tempfile::NamedTempFile;

use crate::{
    errors::ClientResult,
    pipeline::sinks::recording::{PreparedRecording, stage_file},
};

#[derive(Debug, Serialize)]
struct TapRecord {
    unix_ms: u64,
    elapsed_ms: u64,
    event: String,
}

#[derive(Clone)]
pub struct JsonlTap {
    start: Instant,
    writer: Arc<Mutex<Option<Capture>>>,
}

struct Capture {
    target: PathBuf,
    file: BufWriter<NamedTempFile>,
    error: Option<io::Error>,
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
        let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(capture) = state.as_mut()
            && capture.error.is_none()
        {
            capture.error = serde_json::to_writer(&mut capture.file, &rec)
                .map_err(io::Error::other)
                .and_then(|()| capture.file.write_all(b"\n"))
                .err();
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
    pub(crate) fn stage(path: Option<&Path>) -> ClientResult<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let capture = Capture {
            target: path.to_owned(),
            file: stage_file(path)?,
            error: None,
        };
        Ok(Self::Jsonl(JsonlTap {
            start: Instant::now(),
            writer: Arc::new(Mutex::new(Some(capture))),
        }))
    }

    pub(crate) fn finish(self) -> io::Result<Option<PreparedRecording>> {
        let Self::Jsonl(tap) = self else {
            return Ok(None);
        };
        let Some(capture) = tap.writer.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Ok(None);
        };
        if let Some(error) = capture.error {
            return Err(error);
        }
        PreparedRecording::finish(capture.target, capture.file).map(Some)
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
