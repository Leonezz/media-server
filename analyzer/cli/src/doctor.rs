//! A scoped doctor report keeps the session's original issue IDs. Additional
//! decode findings are local to this report and point to source records.
#[cfg(feature = "deep-analysis")]
mod decode;

use std::fmt::Write as _;

use analyzer_core::{AnalysisSession, DiagnosticIssue, SnapshotVec, export::DoctorReport};
use clap::{Args, ValueEnum};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{ProbeError, ReportFormat, Threshold, render_findings, selection::Selection};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Check {
    All,
    Timing,
    References,
    Integrity,
    Transport,
}

impl Check {
    fn category(issue: &DiagnosticIssue) -> Self {
        match issue.code.as_str() {
            "DTS_ROLLBACK" | "PTS_DISCONTINUITY" | "AV_SYNC_DRIFT" | "IVF_INVALID_TIMEBASE" => {
                Self::Timing
            }
            "MISSING_REFERENCE" | "UNRESOLVED_DISPLAY" => Self::References,
            code if code.starts_with("RTP_") => Self::Transport,
            _ => Self::Integrity,
        }
    }
}

#[derive(Args, Default)]
pub struct Request {
    /// Restrict indexed checks, e.g. --check timing,references. Defaults to all.
    #[arg(long, value_enum, value_delimiter = ',')]
    pub check: Vec<Check>,
    #[command(flatten)]
    pub selection: Selection,
    /// Also verify decoded video and PCM within a bounded record budget.
    #[arg(long)]
    pub decode: bool,
    /// Maximum selected media records to test, default 32, maximum 512.
    #[arg(long,requires="decode",value_parser=clap::value_parser!(u32).range(1..=512))]
    pub decode_limit: Option<u32>,
}

#[derive(Default, Serialize)]
struct DecodeCoverage {
    selected: usize,
    checked: usize,
    failed: usize,
    unavailable: usize,
    budget_exceeded: usize,
    next_record: Option<analyzer_core::FrameId>,
    exceptions: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    picture_hashes: Vec<Value>,
}

impl DecodeCoverage {
    fn complete(&self) -> bool {
        self.selected != 0 && self.checked == self.selected
    }
}

pub struct Evaluation<'a> {
    findings: DoctorReport<'a>,
    scope: Option<Value>,
    decode: Option<DecodeCoverage>,
}

impl Request {
    pub fn validate(&self) -> Result<(), ProbeError> {
        self.selection.validate()?;
        if self
            .check
            .iter()
            .enumerate()
            .any(|(i, v)| self.check[..i].contains(v))
            || (self.check.contains(&Check::All) && self.check.len() > 1)
        {
            return Err(ProbeError::Usage(
                "use distinct --check groups or all on its own",
            ));
        }
        if self.decode && !cfg!(feature = "deep-analysis") {
            return Err(ProbeError::Unavailable(
                "decoder checks require the deep-analysis feature",
            ));
        }
        Ok(())
    }

    pub fn evaluate<'a>(&self, s: &'a AnalysisSession) -> Result<Evaluation<'a>, ProbeError> {
        self.validate()?;
        self.selection.check(s)?;
        let report = DoctorReport::new(s);
        if self.check.is_empty() && !self.selection.constrained() && !self.decode {
            return Ok(Evaluation {
                findings: report,
                scope: None,
                decode: None,
            });
        }
        let all = self.check.is_empty() || self.check.contains(&Check::All);
        let mut issues = SnapshotVec::default();
        for issue in &s.diagnostics {
            if (all || self.check.contains(&Check::category(issue)))
                && self.selection.matches_issue(s, issue)
            {
                issues.push(issue.clone());
            }
        }
        #[cfg(feature = "deep-analysis")]
        let decode = self
            .decode
            .then(|| decode::check(self, s, &mut issues))
            .transpose()?;
        #[cfg(not(feature = "deep-analysis"))]
        let decode = None;
        let groups =
            analyzer_inputs::doctor::group_diagnostics_for_records(&issues, &s.frames, &s.packets);
        Ok(Evaluation {
            findings: report.with_findings(issues, groups),
            scope: Some(
                json!({"checks":if all { &[Check::All][..] } else { &self.check },
                "selection":self.selection,"decode":self.decode,"first_local_issue":s.diagnostics.len()}),
            ),
            decode,
        })
    }
}

impl Evaluation<'_> {
    pub fn complete(&self) -> bool {
        self.decode.as_ref().is_none_or(DecodeCoverage::complete)
    }

    pub fn check_exit(
        &self,
        fail_on: Option<Threshold>,
        require_complete: bool,
    ) -> Result<(), ProbeError> {
        if fail_on.is_some_and(|level| match level {
            Threshold::Warning => self.findings.summary.actionable_count() > 0,
            Threshold::Error => self.findings.summary.error_count > 0,
        }) {
            return Err(ProbeError::Gate);
        }
        if require_complete && !self.complete() {
            return Err(ProbeError::Incomplete);
        }
        Ok(())
    }

    pub fn json(&self) -> Result<Value, ProbeError> {
        let mut value = serde_json::to_value(&self.findings)?;
        if let Some(scope) = &self.scope {
            value["scope"] = scope.clone();
            value["coverage"] = json!({"complete":self.complete(),"decode":self.decode});
        }
        Ok(value)
    }

    pub fn render(&self, format: ReportFormat, verbose: bool) -> Result<String, ProbeError> {
        let Some(scope) = &self.scope else {
            return Ok(render_findings(&self.findings, format, verbose)?);
        };
        if format == ReportFormat::Json {
            return Ok(serde_json::to_string_pretty(&self.json()?)?);
        }
        let mut output = render_findings(&self.findings, format, verbose)?;
        writeln!(output, "\nChecks and selection  {scope}").expect("writing a String");
        if let Some(d) = &self.decode {
            writeln!(output,"Decoded records  {}/{} checked, {} failed, {} unavailable, {} beyond budget. Complete = {}",
                d.checked,d.selected,d.failed,d.unavailable,d.budget_exceeded,d.complete()).expect("writing a String");
            if let Some(id) = d.next_record {
                writeln!(output, "Resume from record #{}", id.0).expect("writing a String");
            }
            for hash in &d.picture_hashes {
                writeln!(output, "  Picture hash  {hash}").expect("writing a String");
            }
            for event in &d.exceptions {
                if verbose || event["status"] != "failed" {
                    writeln!(output, "  {event}").expect("writing a String");
                }
            }
        }
        Ok(output)
    }
}
