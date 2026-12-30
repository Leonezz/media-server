//! Translate a bounded JSON request into real typed CLI arguments. No shell
//! or subprocess is involved. The host binds the only recording before the
//! first operation and never accepts another path or URL from a request.
use std::{collections::BTreeMap, fmt};

use clap::{ArgAction, CommandFactory, Parser, ValueEnum};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::Value;

use crate::{Cli, Command, ProbeError, query::Entity};

pub(super) struct Spec(BTreeMap<String, Value>);

impl<'de> Deserialize<'de> for Spec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Spec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an analysis request")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Spec, A::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = input.next_entry::<String, Value>()? {
                    if fields.len() >= 64 || fields.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate or excessive request fields"));
                    }
                }
                Ok(Spec(fields))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

pub(super) struct Step {
    pub id: String,
    pub name: String,
    pub command: Command,
}

fn scalar(value: Value) -> Result<String, ProbeError> {
    match value {
        Value::String(v) => Ok(v),
        Value::Number(v) if v.is_u64() || v.is_i64() => Ok(v.to_string()),
        _ => Err(ProbeError::Usage("expected a string or integer argument")),
    }
}

fn strings(value: Value, separator: &str) -> Result<String, ProbeError> {
    let Value::Array(entries) = value else {
        return scalar(value);
    };
    if entries.is_empty() || entries.len() > 64 {
        return Err(ProbeError::Usage("expected a list of 1 to 64 values"));
    }
    Ok(entries
        .into_iter()
        .map(scalar)
        .collect::<Result<Vec<_>, _>>()?
        .join(separator))
}

impl Spec {
    pub fn id(&self) -> Option<&str> {
        self.0.get("id")?.as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
        })
    }

    pub fn compile(mut self, number: usize) -> Result<Step, ProbeError> {
        let id = self
            .id()
            .ok_or(ProbeError::Usage(
                "each request needs an alphanumeric string id, up to 128 bytes",
            ))?
            .to_owned();
        self.0.remove("id");
        let Some(Value::String(mut name)) = self.0.remove("command") else {
            return Err(ProbeError::Usage("each request needs a command"));
        };
        if name == "query"
            && let Some(Value::String(entity)) = self.0.remove("entity")
        {
            name.push('.');
            name.push_str(&entity);
        }
        let (root, operation) = name
            .split_once('.')
            .map_or((name.as_str(), None), |(root, op)| (root, Some(op)));
        let mut args = vec!["yams-probe".to_owned(), root.to_owned()];
        match (root, operation) {
            ("info" | "capabilities" | "inspect" | "doctor", None) => {}
            ("extract", Some("plan")) => args.push("--dry-run".into()),
            // Share the CLI's entity names, including multi-word ones, without
            // accepting arbitrary option-shaped input in a positional slot.
            ("query", Some(op)) if Entity::from_str(op, false).is_ok() => args.push(op.to_owned()),
            ("video" | "audio", Some(op))
                if !op.is_empty() && op.bytes().all(|c| c.is_ascii_lowercase()) && op != "wav" =>
            {
                args.push(op.to_owned());
            }
            _ => return Err(ProbeError::Usage("expected a read-only analysis command")),
        }
        let cli = Cli::command();
        let sub = cli
            .find_subcommand(root)
            .ok_or(ProbeError::Usage("unknown analysis command"))?;
        for (key, value) in self.0 {
            if !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                return Err(ProbeError::Usage("use snake_case for request arguments"));
            }
            let key = key.replace('_', "-");
            if matches!(
                key.as_str(),
                "demo"
                    | "init"
                    | "vvc-operating-point"
                    | "av2-complete-stream"
                    | "output"
                    | "format"
                    | "require-complete"
                    | "dry-run"
                    | "help"
                    | "version"
            ) {
                return Err(ProbeError::Usage(
                    "file access, output and process flags are not request arguments",
                ));
            }
            let arg = sub
                .get_arguments()
                .find(|a| a.get_long() == Some(&key))
                .ok_or(ProbeError::Usage(
                    "unknown option for this analysis command",
                ))?;
            if matches!(arg.get_action(), ArgAction::SetTrue) {
                match value.as_bool() {
                    Some(true) => args.push(format!("--{key}")),
                    Some(false) => {}
                    None => return Err(ProbeError::Usage("expected a boolean flag")),
                }
                continue;
            }
            if key == "expand"
                && let Value::Array(paths) = value
            {
                if paths.len() > 64 {
                    return Err(ProbeError::Usage("too many expansion paths"));
                }
                for path in paths {
                    args.push(format!("--expand={}", scalar(path)?))
                }
                continue;
            }
            let text = match key.as_str() {
                "xy" | "select" | "check" => strings(value, ",")?,
                "records" => strings(value, "..")?,
                _ => scalar(value)?,
            };
            // Keep the value attached. Even a value starting with "--" is
            // only input to its declared argument parser.
            args.push(format!("--{key}={text}"));
        }
        let parsed = Cli::try_parse_from(args).map_err(|source| ProbeError::PlanOptions {
            number,
            kind: source.kind(),
            source,
        })?;
        match &parsed.command {
            Command::Info { .. } | Command::Capabilities { .. } => {}
            Command::Query(q) => {
                q.prepare_indexed()?;
            }
            Command::Extract { request, .. } if request.dry_run && request.output.is_none() => {
                request.validate()?
            }
            Command::Inspect { request, .. } => allow_unbuilt(request.validate())?,
            Command::Doctor { request, .. } => allow_unbuilt(request.validate())?,
            Command::Video { request, .. } if request.output.is_none() => {
                allow_unbuilt(request.validate())?
            }
            Command::Audio { request, .. } if request.output.is_none() => {
                allow_unbuilt(request.validate())?
            }
            _ => {
                return Err(ProbeError::Usage(
                    "the request would read another input or write a file",
                ));
            }
        }
        Ok(Step {
            id,
            name,
            command: parsed.command,
        })
    }
}

// A portable plan can contain operations that are unavailable in a
// lightweight binary. Return a per-request error and still run its peers.
fn allow_unbuilt(result: Result<(), ProbeError>) -> Result<(), ProbeError> {
    match result {
        Err(ProbeError::Unavailable(_)) => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_query_entity_has_the_same_name_in_read_only_plans() {
        for &entity in Entity::value_variants() {
            let value = entity.to_possible_value().unwrap();
            let spec: Spec = serde_json::from_value(serde_json::json!({
                "id": "test", "command": "query", "entity": value.get_name(),
            }))
            .unwrap();
            let step = spec.compile(1).unwrap();
            assert!(matches!(step.command, Command::Query(q) if q.entity == entity));
        }
    }
}
