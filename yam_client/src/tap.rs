use std::{
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{HttpBodyKind, NoopTap, TapEvent, WireTap};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{ClientError, ClientResult},
    pipeline::sinks::recording::{PreparedRecording, StagedRecording},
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
    failed: CancellationToken,
}

struct Capture {
    file: StagedRecording,
    records: u64,
    error: Option<ClientError>,
}

impl WireTap for JsonlTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(capture) = state.as_mut() else {
            return;
        };
        if capture.error.is_some() {
            return;
        }
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let elapsed_ms = now.saturating_duration_since(self.start).as_millis() as u64;
        let rec = TapRecord {
            unix_ms,
            elapsed_ms,
            event: format!("{event:?}"),
        };
        // serde_json's From conversion restores the original I/O error,
        // including its OS code, rather than wrapping it as ErrorKind::Other.
        let result = serde_json::to_writer(&mut capture.file.writer, &rec)
            .map_err(io::Error::from)
            .and_then(|()| capture.file.writer.write_all(b"\n"))
            .ctx(ClientError::TapWrite, |e| {
                frame!("tap.write", records_completed = capture.records).with_reason(e.diagnostic())
            });
        match result {
            Ok(()) => capture.records += 1,
            Err(error) => {
                capture.error = Some(error);
                self.failed.cancel();
            }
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
            file: StagedRecording::open(path.to_owned()).ctx(ClientError::TapOpen, |e| {
                frame!("tap.stage").with_reason(e.diagnostic())
            })?,
            records: 0,
            error: None,
        };
        Ok(Self::Jsonl(JsonlTap {
            start: Instant::now(),
            writer: Arc::new(Mutex::new(Some(capture))),
            failed: CancellationToken::new(),
        }))
    }

    #[cfg(test)]
    pub(crate) fn read_only(path: &Path, capacity: usize) -> Self {
        let tap = Self::stage(Some(path)).unwrap();
        if let Self::Jsonl(jsonl) = &tap {
            let mut guard = jsonl.writer.lock().unwrap();
            guard.as_mut().unwrap().file.make_read_only(capacity);
        }
        tap
    }

    /// Only the pipeline supervisor consumes this notification. Taking the
    /// capture also makes every outstanding clone inert during shutdown.
    pub(crate) async fn write_failure(&self) -> ClientError {
        let Self::Jsonl(tap) = self else {
            return std::future::pending().await;
        };
        tap.failed.cancelled().await;
        let mut capture = tap
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("supervisor consumes the failure once");
        // The staged file will be removed. Avoid retrying a failed write on Drop.
        capture.file.discard();
        capture
            .error
            .take()
            .expect("failure stored before notification")
    }

    pub(crate) fn finish(self) -> ClientResult<Option<PreparedRecording>> {
        let Self::Jsonl(tap) = self else {
            return Ok(None);
        };
        let Some(capture) = tap.writer.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Ok(None);
        };
        if let Some(error) = capture.error {
            capture.file.discard();
            return Err(error);
        }
        capture
            .file
            .finish()
            .ctx(ClientError::TapFinish, |e| {
                frame!("tap.finish", records = capture.records).with_reason(e.reason())
            })
            .map(Some)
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
