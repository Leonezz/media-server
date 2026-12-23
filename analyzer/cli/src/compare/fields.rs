use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Value, json};

use super::{Records, Sources};
use crate::{ProbeError, inspect, output::Report, selection::Page};

/// Tree IDs and node numbers belong to one read. Pair repeat occurrences in
/// structural order and retain the independent physical location on each side.
#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct Key<'a> {
    layer: &'a str,
    sibling: u64,
    attachment: Vec<(&'a str, u64)>,
    path: &'a str,
}

type Fields<'a> = BTreeMap<Key<'a>, Vec<&'a Value>>;

fn index(report: &Report) -> Fields<'_> {
    let mut fields = Fields::new();
    let data = &report.data;
    for row in data["rows"].as_array().into_iter().flatten() {
        if row["type"] == "group" {
            continue;
        }
        let mut tree = &data["trees"][row["tree"].as_u64().unwrap() as usize];
        let layer = &data["layers"][tree["layer"].as_u64().unwrap() as usize];
        let mut attachment = Vec::new();
        while !tree["attachment"].is_null() {
            let link = &tree["attachment"];
            attachment.push((
                link["parent_path"].as_str().unwrap_or_default(),
                link["index"].as_u64().unwrap(),
            ));
            tree = &data["trees"][link["tree"].as_u64().unwrap() as usize];
        }
        attachment.reverse();
        let key = Key {
            layer: layer["role"].as_str().unwrap_or_default(),
            sibling: layer["sibling"].as_u64().unwrap(),
            attachment,
            path: row["path"].as_str().unwrap(),
        };
        fields.entry(key).or_default().push(row);
    }
    fields
}

fn comparable(row: &Value) -> bool {
    matches!(
        row["type"].as_str(),
        Some("int" | "uint" | "float" | "bool")
    ) && row["status"] == "Ok"
        && !row["value"].is_null()
}

fn status(left: Option<&Value>, right: Option<&Value>, complete: [bool; 2]) -> &'static str {
    match (left, right) {
        (Some(a), Some(b)) if comparable(a) && comparable(b) => {
            if ["type", "value", "unit", "coding"]
                .iter()
                .all(|&key| a[key] == b[key])
            {
                "equal"
            } else {
                "changed"
            }
        }
        (Some(_), None) if complete[1] => "left_only",
        (None, Some(_)) if complete[0] => "right_only",
        _ => "unavailable",
    }
}

pub(super) fn compare(
    s: &Sources<'_>,
    ids: Records,
    mut request: inspect::Request,
    changes_only: bool,
    page: &Page,
) -> Result<Report, ProbeError> {
    request.record = Some(ids.left.0);
    let left = request.compare_fields(s.left)?;
    request.record = Some(ids.right.0);
    let right = request.compare_fields(s.right)?;
    let mut report = Report::new("compare.fields", Some(s.left), ids.selection(), json!({}));
    report.selection["path"] = json!(request.path);
    report.selection["deep"] = request.deep.into();
    report.selection["changes_only"] = changes_only.into();
    let mut complete = [true; 2];
    for (i, (side, read)) in [("left", &left), ("right", &right)].into_iter().enumerate() {
        if read.status == "partial" {
            complete[i] = false;
            report.partial(
                json!({"code":"incomplete_syntax","side":side,"diagnostics":read.diagnostics}),
            );
        }
        if read.data["next_cursor"].is_number() {
            complete[i] = false;
            report.partial(json!({"code":"field_budget_exceeded","side":side,"matched":read.coverage["matched_nodes"]}));
        }
    }
    let a = index(&left);
    let b = index(&right);
    if a.is_empty() && b.is_empty() && complete == [true, true] {
        return Err(ProbeError::Usage(
            "no comparable fields in the selected syntax",
        ));
    }
    let mut omitted = 0;
    let mut counts = BTreeMap::new();
    let mut rows = Vec::new();
    let mut next = None;
    for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
        let aa = a.get(key).map_or(&[][..], Vec::as_slice);
        let bb = b.get(key).map_or(&[][..], Vec::as_slice);
        for occurrence in 0..aa.len().max(bb.len()) {
            let left = aa.get(occurrence).copied();
            let right = bb.get(occurrence).copied();
            let status = status(left, right, complete);
            *counts.entry(status).or_insert(0usize) += 1;
            if changes_only && status == "equal" {
                continue;
            }
            if omitted < page.cursor {
                omitted += 1;
            } else if rows.len() < page.limit as usize {
                rows.push(json!({"key":key,"occurrence":occurrence,"status":status,"left":left,"right":right}));
            } else {
                next = page.cursor.checked_add(rows.len());
            }
        }
    }
    if let Some(n) = counts.get("unavailable") {
        report.partial(json!({"code":"non_scalar_or_unverified","count":n}));
    }
    report.data = json!({"counts":counts,"rows":rows,"next_cursor":next});
    Ok(report)
}
