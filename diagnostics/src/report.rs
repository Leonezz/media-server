use std::{error::Error, fmt, io, sync::Arc};

use crate::{Context, ContextError, Field, Reason, Value};

/// Count all sources, including third-party wrappers. This also bounds cycles.
pub const MAX_CHAIN_DEPTH: usize = 32;

/// An owned snapshot suitable for a logging or telemetry boundary. It contains
/// no error objects and never invokes their `Display` or `Debug` implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticReport {
    frames: Vec<Context>,
    truncated: bool,
}

impl DiagnosticReport {
    /// Follow the ordinary `Error::source` chain, including through unmodified
    /// wrappers. Only explicitly attached context is exported.
    pub fn capture(error: &(dyn Error + 'static)) -> Self {
        let mut frames = Vec::new();
        let mut truncated = false;
        let mut current = Some(error);
        for _ in 0..MAX_CHAIN_DEPTH {
            let Some(error) = current else { break };
            // io::Error::source() also skips its immediate payload. Count it
            // as a separate step, including when I/O errors are nested.
            if let Some(inner) = error
                .downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
            {
                current = Some(inner);
                continue;
            }
            // Box and Arc forward source() to their contents, so the wrapped
            // context itself would otherwise be skipped.
            let link = error
                .downcast_ref::<ContextError>()
                .or_else(|| error.downcast_ref::<Box<ContextError>>().map(Box::as_ref))
                .or_else(|| error.downcast_ref::<Arc<ContextError>>().map(Arc::as_ref));
            if let Some(link) = link {
                truncated |= link.context().truncated();
                frames.push(link.context().clone());
            }
            current = error.source();
        }
        Self {
            frames,
            truncated: truncated || current.is_some(),
        }
    }

    /// Contexts in source-chain order, from the outer boundary to the cause.
    pub fn frames(&self) -> &[Context] {
        &self.frames
    }

    /// Prefer the most specific (innermost) explicit classification.
    pub fn reason(&self) -> Option<&Reason> {
        self.frames.iter().rev().find_map(Context::reason)
    }

    pub fn code(&self) -> &'static str {
        self.reason().map_or("unclassified", Reason::code)
    }

    /// Set if any field, propagation site or part of the chain was omitted.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

fn write_fields(f: &mut fmt::Formatter<'_>, fields: &[Field]) -> fmt::Result {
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

/// A synchronous owner-side destination for reports. Propagating or dropping
/// errors never emits events. The boundary that handles the failure decides
/// whether to record it. Exporters own their I/O and serialized byte budgets.
pub trait FailureSink: Send + Sync {
    fn record(&self, report: &DiagnosticReport);
}
