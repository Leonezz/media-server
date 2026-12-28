//! Bounded output for recoverable failures. A parser can emit a typed fact
//! without needing a subscriber, a logging dependency, or the original payload.

use std::fmt;

use crate::{ContextFrame, DiagnosticReport};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SampleLevel {
    Detail,
    Warning,
}

#[derive(Clone, Debug)]
pub struct DiagnosticSample {
    pub level: SampleLevel,
    pub context: ContextFrame,
    pub report: DiagnosticReport,
    pub count: u64,
}

impl fmt::Display for DiagnosticSample {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.report)?;
        crate::report::write_fields(f, self.context.fields())
    }
}

/// Retain the first samples even if a consumer polls diagnostics infrequently.
/// The counter records omitted samples, not the total number of media losses.
#[derive(Debug, Default)]
pub struct DiagnosticSamples {
    pending: Vec<DiagnosticSample>,
    omitted: u64,
}

impl DiagnosticSamples {
    const LIMIT: usize = 32;

    pub fn record(
        &mut self,
        level: SampleLevel,
        context: ContextFrame,
        report: DiagnosticReport,
        count: u64,
    ) {
        if self.pending.len() < Self::LIMIT {
            self.pending.push(DiagnosticSample {
                level,
                context,
                report,
                count,
            });
        } else {
            self.omitted = self.omitted.saturating_add(1);
        }
    }

    pub fn samples(&self) -> &[DiagnosticSample] {
        &self.pending
    }

    pub fn omitted(&self) -> u64 {
        self.omitted
    }
}

/// Emit a sample batch in the caller's tracing context. As for [crate::log_failure],
/// only the consumer links tracing and chooses whether to emit the facts at all.
#[macro_export]
macro_rules! log_samples {
    ($samples:expr) => {{
        let batch = &$samples;
        for sample in batch.samples() {
            match sample.level {
                $crate::SampleLevel::Detail => $crate::log_samples!(@emit DEBUG, sample),
                $crate::SampleLevel::Warning => $crate::log_samples!(@emit WARN, sample),
            }
        }
        let omitted = batch.omitted();
        if omitted != 0 {
            ::tracing::warn!(operation = "diagnostics.drain", code = "diagnostics.samples_omitted", omitted, "diagnostic sample limit reached");
        }
    }};
    (@emit $level:ident, $sample:expr) => {{
        ::tracing::event!(
            ::tracing::Level::$level,
            operation = $sample.context.operation(),
            code = $sample.report.code(),
            truncated = $sample.report.truncated() || $sample.context.truncated(),
            count = $sample.count, error = %$sample, "media ingest diagnostic"
        );
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frame, reason};

    #[test]
    fn preserves_the_first_bounded_samples_and_their_numeric_context() {
        let mut batch = DiagnosticSamples::default();
        for seq in 1..=DiagnosticSamples::LIMIT + 5 {
            batch.record(
                SampleLevel::Detail,
                frame!("rtp.ingest", seq),
                DiagnosticReport::from_reason(reason!("rtp.payload_type")),
                seq as u64,
            );
        }
        assert_eq!(batch.omitted(), 5);
        assert_eq!(batch.samples().len(), DiagnosticSamples::LIMIT);
        assert_eq!(batch.samples()[0].to_string(), "rtp.payload_type seq=1");
        assert_eq!(
            batch.samples().last().unwrap().count,
            DiagnosticSamples::LIMIT as u64
        );
    }
}
