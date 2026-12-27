use std::{
    error::Error,
    fmt, io,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{Context, ContextError, Field, Reason, Value};

/// Count all sources, including third-party wrappers. This also bounds cycles.
pub const MAX_CHAIN_DEPTH: usize = 32;

fn next_source<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    // io::Error::source() skips its immediate payload.
    match error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
    {
        Some(inner) => Some(inner),
        None => error.source(),
    }
}

/// Inspect typed causes, including the error itself and I/O payloads. The
/// same depth limit protects consumers from cyclic third-party chains.
pub fn causes<'a>(
    error: &'a (dyn Error + 'static),
) -> impl Iterator<Item = &'a (dyn Error + 'static)> {
    std::iter::successors(Some(error), |&current| next_source(current)).take(MAX_CHAIN_DEPTH)
}

fn downcast<'a, E: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a E> {
    // Box and Arc forward source() and would otherwise skip the wrapped type.
    error
        .downcast_ref::<E>()
        .or_else(|| error.downcast_ref::<Box<E>>().map(Box::as_ref))
        .or_else(|| error.downcast_ref::<Arc<E>>().map(Arc::as_ref))
}

/// Iterate over every matching cause, including nested variants of one error
/// enum. This also recognizes concrete types behind Box and Arc.
pub fn typed_causes<'a, E: Error + 'static>(
    error: &'a (dyn Error + 'static),
) -> impl Iterator<Item = &'a E> {
    causes(error).filter_map(downcast::<E>)
}

/// Find the first matching concrete cause without formatting the chain.
pub fn find_source<'a, E: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a E> {
    typed_causes::<E>(error).next()
}

/// An owned snapshot suitable for a logging or telemetry boundary. It contains
/// no error objects and never invokes their `Display` or `Debug` implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticReport {
    frames: Vec<Context>,
    fallback: Option<Reason>,
    truncated: bool,
}

impl DiagnosticReport {
    /// Classify a status snapshot like [Self::reason] before fallback, without
    /// allocating a report or copying the context frames into a watch channel.
    pub fn attached_reason<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a Reason> {
        typed_causes::<ContextError>(error)
            .filter_map(|link| link.context().reason())
            .last()
    }

    /// Follow the ordinary `Error::source` chain, including through unmodified
    /// wrappers. Only explicitly attached context is exported.
    pub fn capture(error: &(dyn Error + 'static)) -> Self {
        let mut frames = Vec::new();
        let mut truncated = false;
        let mut current = Some(error);
        for _ in 0..MAX_CHAIN_DEPTH {
            let Some(error) = current else { break };
            if let Some(link) = downcast::<ContextError>(error) {
                truncated |= link.context().truncated();
                frames.push(link.context().clone());
            }
            current = next_source(error);
        }
        Self {
            frames,
            fallback: None,
            truncated: truncated || current.is_some(),
        }
    }

    /// A local failure with no underlying error object.
    pub fn from_reason(reason: Reason) -> Self {
        Self {
            frames: Vec::new(),
            truncated: reason.truncated(),
            fallback: Some(reason),
        }
    }

    /// Classify failures that have no more specific attached reason.
    #[must_use]
    pub fn with_fallback(mut self, reason: Reason) -> Self {
        if self.reason().is_none() {
            self.truncated |= reason.truncated();
            self.fallback = Some(reason);
        }
        self
    }

    /// Contexts in source-chain order, from the outer boundary to the cause.
    pub fn frames(&self) -> &[Context] {
        &self.frames
    }

    /// Prefer the most specific (innermost) explicit classification.
    pub fn reason(&self) -> Option<&Reason> {
        self.frames
            .iter()
            .rev()
            .find_map(Context::reason)
            .or(self.fallback.as_ref())
    }

    pub fn code(&self) -> &'static str {
        self.reason().map_or("unclassified", Reason::code)
    }

    /// Set if any field, propagation site or part of the chain was omitted.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

pub(super) fn write_fields(f: &mut fmt::Formatter<'_>, fields: &[Field]) -> fmt::Result {
    for field in fields {
        write!(f, " {}=", field.key)?;
        match field.value {
            Value::Bool(value) => write!(f, "{value}")?,
            Value::Signed(value) => write!(f, "{value}")?,
            Value::Unsigned(value) => write!(f, "{value}")?,
            Value::Label(value) => f.write_str(value)?,
        }
    }
    Ok(())
}

impl fmt::Display for DiagnosticReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())?;
        if let Some(reason) = self.reason() {
            write_fields(f, reason.fields())?;
            if let Some(origin) = reason.origin() {
                write!(f, " at {origin}")?;
            }
        }
        for frame in &self.frames {
            for site in frame.propagation().iter().rev() {
                write!(f, " -> {site}")?;
            }
            write!(f, " -> {}", frame.operation())?;
            if let Some(variant) = frame.variant()
                && variant != frame.operation()
            {
                write!(f, " [{variant}]")?;
            }
            write_fields(f, frame.fields())?;
            write!(f, " at {}", frame.location())?;
        }
        if self.truncated {
            f.write_str(" [truncated]")?;
        }
        Ok(())
    }
}

/// A per-owner counter for a single class of recurring failures. Use
/// `record` for lifetime sampling, or `record_at` for long-lived I/O loops.
/// Neither path reads a clock, schedules a timer or shares mutable state.
#[derive(Debug, Default)]
pub struct FailureCount {
    total: u64,
    // Only the windowed path needs an epoch. Derive its count from the
    // lifetime total so rollover never discards the cumulative volume.
    window: Option<(Instant, u64)>,
}

impl FailureCount {
    /// Sample occurrences 1, 2, 4, 8, ... for the owner's lifetime.
    #[must_use]
    pub fn record(&mut self) -> Option<u64> {
        self.total = self.total.saturating_add(1);
        self.total.is_power_of_two().then_some(self.total)
    }

    /// Sample occurrences 1, 2, 4, 8, ... within each one-minute window,
    /// returning the lifetime total. The first failure after an idle period
    /// starts a new window. A stale observation cannot rewind that window.
    #[must_use]
    pub fn record_at(&mut self, now: Instant) -> Option<u64> {
        const WINDOW: Duration = Duration::from_secs(60);
        let (start, before) = self.window.get_or_insert((now, self.total));
        if now.saturating_duration_since(*start) >= WINDOW {
            *start = now;
            *before = self.total;
        }
        self.total = self.total.saturating_add(1);
        (self.total - *before)
            .is_power_of_two()
            .then_some(self.total)
    }

    pub fn total(&self) -> u64 {
        self.total
    }
}

/// Emit one structured event at the boundary that handles a failure. The
/// caller supplies `tracing` and owns its subscriber, level and public fields.
/// Neither the error nor the fallback expression is evaluated when disabled.
/// Non-tracing hosts can use [FailureSink] or [DiagnosticReport] directly.
///
/// ```
/// use yams_diagnostics::{log_failure, reason};
/// let error = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
/// log_failure!(WARN, "session.flush", &error, reason!("session.io"),
///              "session flush failed", session_id = 42);
/// ```
#[macro_export]
macro_rules! log_failure {
    ($level:ident, $operation:literal, $error:expr, $fallback:expr,
        $message:literal $(, $key:ident = $value:expr)* $(,)?) => {{
        if ::tracing::enabled!(::tracing::Level::$level) {
            let report = $crate::DiagnosticReport::capture($error).with_fallback($fallback);
            ::tracing::event!(
                ::tracing::Level::$level,
                operation = $operation, code = report.code(),
                truncated = report.truncated(), error = %report,
                $($key = $value,)* $message
            );
        }
    }};
}

/// Report a task exit to the caller's tracing subscriber. A Tokio JoinError's
/// Display and Debug may contain the panic payload. Neither is inspected here.
#[macro_export]
macro_rules! log_task_exit {
    ($operation:literal, $error:expr) => {{
        let error = $error;
        if error.is_cancelled() {
            ::tracing::debug!(operation = $operation, task_id = %error.id(),
                code = "task.cancelled", "task cancelled");
        } else {
            ::tracing::error!(operation = $operation, task_id = %error.id(),
                code = "task.panicked", "task panicked");
        }
    }};
}

/// A synchronous owner-side destination for reports. Propagating or dropping
/// errors never emits events. The boundary that handles the failure decides
/// whether to record it. Exporters own their I/O and serialized byte budgets.
pub trait FailureSink: Send + Sync {
    fn record(&self, report: &DiagnosticReport);
}
