//! Read the archive directly. It contains no recording or playable media.

use std::{num::NonZeroU64, path::PathBuf};

use clap::Args;
use serde_json::json;

use analyzer_core::tap_archive::{
    RtpNegotiationId, TAP_VERSION, TapArchive, TapFocus, TapSelection, UnitStatus,
};

use crate::{
    ProbeError,
    output::{Format, Report},
    selection::Page,
};

#[derive(Args)]
pub struct Request {
    /// JSONL file written by yam_client --tap-out.
    #[arg(value_name = "FILE")]
    file: PathBuf,
    /// Session ID in this archive. Required for any identity lookup.
    #[arg(long)]
    session: Option<NonZeroU64>,
    /// Original frame sequence, including queue triggers and affected frames.
    #[arg(long, requires = "session", group = "focus")]
    frame_seq: Option<u64>,
    /// Transport unit ID, including references to it in other events.
    #[arg(long, requires = "session", group = "focus")]
    unit: Option<u64>,
    /// One-based archive event sequence, checked against the selected session.
    #[arg(long, requires = "session", group = "focus")]
    event: Option<NonZeroU64>,
    /// Remote SDP, installed tracks and decisions with this negotiation ID.
    #[arg(long, requires = "session", group = "focus")]
    negotiation: Option<u64>,
    /// Narrow a negotiation to the configuration and decisions of one receiver.
    #[arg(long, requires = "negotiation", conflicts_with_all = ["event", "frame_seq", "unit"])]
    track_key: Option<u64>,
    #[command(flatten)]
    page: Page,
    #[arg(long, value_enum, default_value_t)]
    pub format: Format,
}

impl Request {
    pub fn run(&self) -> Result<Report, ProbeError> {
        let archive = TapArchive::open(&self.file)?;
        let selection = self.session.map_or(TapSelection::Archive, |id| {
            let focus = self
                .frame_seq
                .map(TapFocus::Frame)
                .or_else(|| self.unit.map(TapFocus::Unit))
                .or_else(|| self.event.map(TapFocus::Event))
                .or_else(|| {
                    self.negotiation.map(|n| TapFocus::Negotiation {
                        id: RtpNegotiationId(n),
                        track_key: self.track_key,
                    })
                })
                .unwrap_or(TapFocus::Timeline);
            TapSelection::Session(id, focus)
        });
        let events = archive.select(selection);
        let matched = events.len();
        let rows: Vec<_> = events
            .skip(self.page.cursor)
            .take(self.page.limit as usize)
            .collect();
        let next_cursor = self
            .page
            .cursor
            .checked_add(rows.len())
            .filter(|&n| n < matched);
        let mut report = Report::new(
            "tap",
            None,
            json!({
                "session": self.session, "frame_seq": self.frame_seq, "unit": self.unit,
                "event": self.event, "negotiation": self.negotiation, "track_key": self.track_key,
                "cursor": self.page.cursor, "limit": self.page.limit,
            }),
            json!({"rows":rows, "next_cursor":next_cursor}),
        );
        report.source = json!({
            "name":"WireTap", "tap_version":TAP_VERSION, "sha256":archive.sha256(),
            "events":archive.select(TapSelection::Archive).len(), "sessions":archive.session_count(),
        });
        report.coverage = json!({
            "complete":true, "scope":"page", "matched_events":matched, "returned_events":rows.len(),
        });
        if matched == 0 {
            report.partial(json!({"code":"tap.missing_event"}));
        }
        // An intact producer list and the availability of the referenced
        // events are independent. Pagination does not alter either fact.
        for status in [
            UnitStatus::Partial,
            UnitStatus::Unknown,
            UnitStatus::BudgetExceeded,
        ] {
            let count = rows
                .iter()
                .filter(|row| row.unit_statuses().any(|value| value == status))
                .count();
            if count != 0 {
                report.partial(json!({"code":"tap.unit_status", "status":status, "events":count}));
            }
        }
        let missing = rows.iter().filter(|row| row.missing_event()).count();
        if missing != 0 {
            report.partial(json!({"code":"tap.missing_event", "events":missing}));
        }
        let unbound = rows
            .iter()
            .filter(|row| row.unknown_configuration())
            .count();
        if unbound != 0 {
            report.partial(json!({"code":"tap.unknown_configuration", "events":unbound}));
        }
        Ok(report)
    }
}
