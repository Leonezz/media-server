//! One source, one immutable index. A finite plan validates its whole command
//! list before opening the source. The stdio interface isolates bad lines.
mod request;

use std::{
    collections::HashSet,
    fs::File,
    io::{self, BufRead, Read, Write},
    path::Path,
};

use analyzer_core::AnalysisSession;
use serde::Deserialize;
use serde_json::{Value, json};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use self::request::{Spec, Step};
use crate::{
    Command, InputArgs, ProbeError, catalog,
    output::{Format, Report},
};

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_STEPS: usize = 64;
const MAX_RESULT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    queries: Vec<Spec>,
}

pub struct Plan(Vec<Step>);

fn read_error(error: &io::Error) -> yams_diagnostics::ContextFrame {
    frame!("probe.read_plan").with_reason(error.diagnostic())
}

impl Plan {
    pub fn open(path: &Path) -> Result<Self, ProbeError> {
        if path == Path::new("-") {
            Self::read(io::stdin().lock())
        } else {
            Self::read(File::open(path).ctx(ProbeError::PlanRead, read_error)?)
        }
    }

    fn read(input: impl Read) -> Result<Self, ProbeError> {
        let mut data = Vec::new();
        input
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_to_end(&mut data)
            .ctx(ProbeError::PlanRead, read_error)?;
        if data.len() > MAX_REQUEST_BYTES {
            return Err(ProbeError::Usage("analysis plan exceeds 1 MiB"));
        }
        let document: Document = serde_json::from_slice(&data).map_err(ProbeError::PlanJson)?;
        if document.version != 1 || !(1..=MAX_STEPS).contains(&document.queries.len()) {
            return Err(ProbeError::Usage(
                "expected plan version 1 with 1 to 64 requests",
            ));
        }
        let mut ids = HashSet::new();
        let mut steps = Vec::new();
        for (index, spec) in document.queries.into_iter().enumerate() {
            let step = spec.compile(index + 1)?;
            if !ids.insert(step.id.clone()) {
                return Err(ProbeError::Usage("duplicate request id"));
            }
            steps.push(step);
        }
        Ok(Self(steps))
    }

    pub fn write(
        &self,
        session: &AnalysisSession,
        out: &mut impl Write,
        format: Format,
        strict: bool,
    ) -> Result<(), ProbeError> {
        let (report, error) = self.evaluate(session, strict)?;
        report.write(out, format, false)?;
        error.map_or(Ok(()), Err)
    }

    pub fn evaluate(
        &self,
        session: &AnalysisSession,
        strict: bool,
    ) -> Result<(Report, Option<ProbeError>), ProbeError> {
        let mut rows = Vec::new();
        let mut remaining = MAX_RESULT_BYTES;
        let mut first = None;
        let mut incomplete = 0;
        for step in &self.0 {
            let (reply, error) = step.reply(session, strict, remaining);
            remaining = remaining.saturating_sub(size(&reply)?);
            if reply["status"] != "ok" {
                incomplete += 1;
            }
            if first.is_none() {
                first = error;
            }
            rows.push(reply);
        }
        let mut report = Report::new(
            "run",
            Some(session),
            json!({"version":1}),
            json!({"rows":rows}),
        );
        if incomplete > 0 {
            report.partial(json!({"code":"incomplete_requests","count":incomplete}));
        }
        Ok((report, first))
    }
}

struct Size(usize);

impl Write for Size {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn size(value: &Value) -> Result<usize, ProbeError> {
    let mut count = Size(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

fn failure(id: Option<&str>, name: Option<&str>, error: &ProbeError) -> Value {
    json!({"schema":"yams.run.item.v1","id":id,"command":name,"status":"error",
        "exit_code":error.status(),"error":error.public_message()})
}

impl Step {
    fn execute(
        &self,
        s: &AnalysisSession,
        strict: bool,
    ) -> Result<(Value, bool, Option<ProbeError>), ProbeError> {
        let input = InputArgs::default();
        let report = match &self.command {
            Command::Info { track, verbose, .. } => catalog::info(s, *track, *verbose)?,
            Command::Capabilities {
                codec,
                track,
                record,
                ..
            } => catalog::capabilities(Some(s), codec.as_deref(), *track, *record, Format::Json)?,
            Command::Query(query) => query.prepare_indexed()?.execute(Some(s))?,
            Command::Inspect { request, .. } => request.inspect(s)?,
            Command::Video { request, .. } if request.output.is_none() => {
                request.run(s, &input, strict)?
            }
            Command::Audio { request, .. } if request.output.is_none() => request.run(s, &input)?,
            Command::Extract { request, .. } if request.dry_run => {
                request.run(s, &input, strict)?
            }
            Command::Doctor {
                request, fail_on, ..
            } => {
                let evaluation = request.evaluate(s)?;
                let result = evaluation.check_exit(*fail_on, strict);
                return Ok((evaluation.json()?, evaluation.complete(), result.err()));
            }
            _ => return Err(ProbeError::Usage("expected a read-only analysis command")),
        };
        let complete = report.status == "ok";
        let error = (strict && !complete).then_some(ProbeError::Incomplete);
        Ok((serde_json::to_value(report)?, complete, error))
    }

    fn reply(
        &self,
        s: &AnalysisSession,
        strict: bool,
        budget: usize,
    ) -> (Value, Option<ProbeError>) {
        let attempt = || {
            if budget == 0 {
                return Err(ProbeError::Unavailable(
                    "result budget exceeded, narrow the selection",
                ));
            }
            let (result, complete, error) = self.execute(s, strict)?;
            if size(&result)? > budget {
                return Err(ProbeError::Unavailable(
                    "result budget exceeded, narrow the selection",
                ));
            }
            let status = if matches!(error, Some(ProbeError::Gate)) {
                "gate_failed"
            } else if complete {
                "ok"
            } else {
                "partial"
            };
            let mut reply = json!({"schema":"yams.run.item.v1","id":self.id,"command":self.name,
                "status":status,"exit_code":error.as_ref().map_or(0,ProbeError::status)});
            reply["result"] = result;
            Ok((reply, error))
        };
        match attempt() {
            Ok(v) => v,
            Err(error) => (
                failure(Some(&self.id), Some(&self.name), &error),
                Some(error),
            ),
        }
    }
}

pub fn serve(
    session: &AnalysisSession,
    mut input: impl BufRead,
    out: &mut impl Write,
    strict: bool,
) -> Result<(), ProbeError> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = Read::by_ref(&mut input)
            .take(MAX_REQUEST_BYTES as u64 + 2)
            .read_until(b'\n', &mut line)
            .ctx(ProbeError::PlanRead, read_error)?;
        if n == 0 {
            break;
        }
        let ended = line.last() == Some(&b'\n');
        if ended {
            line.pop();
        }
        let reply = if line.len() > MAX_REQUEST_BYTES {
            if !ended {
                input
                    .skip_until(b'\n')
                    .ctx(ProbeError::PlanRead, read_error)?;
            }
            failure(None, None, &ProbeError::Usage("request exceeds 1 MiB"))
        } else if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        } else {
            match serde_json::from_slice::<Spec>(&line) {
                Ok(spec) => {
                    let id = spec.id().map(str::to_owned);
                    match spec.compile(1) {
                        Ok(step) => step.reply(session, strict, MAX_RESULT_BYTES).0,
                        Err(error) => failure(id.as_deref(), None, &error),
                    }
                }
                Err(source) => failure(None, None, &ProbeError::PlanJson(source)),
            }
        };
        writeln!(out, "{}", serde_json::to_string(&reply)?)?;
        out.flush()?;
    }
    Ok(())
}
