//! Marker-only Firefox profiles. No synthetic stack samples or CPU deltas.
use std::{
    collections::HashMap,
    fs,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    thread::ThreadId,
    time::{Instant, SystemTime},
};

use fxprof_processed_profile::{
    CategoryColor, CategoryHandle, Marker, MarkerFieldFlags, MarkerFieldFormat, MarkerLocations,
    MarkerTiming, MarkerTypeHandle, Profile, RuntimeSchemaMarkerField, RuntimeSchemaMarkerSchema,
    SamplingInterval, StringHandle, Timestamp,
};
use smallvec::SmallVec;

use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use super::{Fields, Mark, ProfileError, ProfileResult, Track};

pub(super) struct Capture {
    pub origin: Instant,
    pub wall_time: SystemTime,
    pub foreground: ThreadId,
    pub marks: Vec<Mark>,
}

impl Capture {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            wall_time: SystemTime::now(),
            foreground: std::thread::current().id(),
            marks: Vec::new(),
        }
    }

    pub fn encode(mut self, stop: Instant) -> Profile {
        let mut profile = Profile::new(
            "YAMS Analyzer",
            self.wall_time.into(),
            SamplingInterval::from_millis(1),
        );
        let ui = profile.add_category("GPUI", CategoryColor::Purple);
        let app = profile.add_category("Analyzer", CategoryColor::Blue);
        let waits = profile.add_category("Queue delays", CategoryColor::Orange);
        let timestamp = |time: Instant| {
            Timestamp::from_nanos_since_reference(
                time.saturating_duration_since(self.origin).as_nanos() as u64,
            )
        };
        let start = timestamp(self.origin);
        let process = profile.add_process("YAMS Analyzer", std::process::id(), start);
        profile.set_process_end_time(process, timestamp(stop));
        let main = profile.add_thread(process, 1, start, true);
        profile.set_thread_name(main, "UI");
        profile.add_initial_selected_thread(main);
        profile.add_initial_visible_thread(main);
        let mut threads =
            HashMap::from([(Track::Gpui, main), (Track::Thread(self.foreground), main)]);
        let mut schemas = HashMap::new();

        self.marks.sort_by_key(|m| m.start);
        for mark in self.marks {
            let tid = threads.len() as u32;
            let thread = *threads.entry(mark.track).or_insert_with(|| {
                let thread = profile.add_thread(process, tid, start, false);
                let name = match mark.track {
                    Track::Wait => "Decode waits".to_owned(),
                    _ => format!("Worker {tid}"),
                };
                profile.set_thread_name(thread, &name);
                profile.set_thread_show_markers_in_timeline(thread, true);
                profile.add_initial_visible_thread(thread);
                thread
            });
            let category = match mark.track {
                Track::Gpui => ui,
                Track::Thread(_) => app,
                Track::Wait => waits,
            };
            let keys: SmallVec<[_; 6]> = mark.fields.0.iter().map(|f| f.0).collect();
            let schema = *schemas
                .entry(keys)
                .or_insert_with_key(|keys| profile.register_marker_type(schema_for(keys)));
            let at = timestamp(mark.start);
            let timing = match mark.end {
                Some(end) => MarkerTiming::Interval(at, timestamp(end)),
                None => MarkerTiming::Instant(at),
            };
            let name = profile.intern_string(mark.name);
            profile.add_marker(
                thread,
                timing,
                NumericMarker {
                    name,
                    category,
                    schema,
                    fields: mark.fields,
                },
            );
        }
        profile
    }
}

// Each distinct field list has one schema. Preserve numeric values for filtering
// and convert nanoseconds to the millisecond unit required by Firefox.
fn schema_for(keys: &[&str]) -> RuntimeSchemaMarkerSchema {
    RuntimeSchemaMarkerSchema {
        type_name: if keys.is_empty() {
            "YAMS.Activity".into()
        } else {
            format!("YAMS.{}", keys.join("."))
        },
        description: None,
        locations: MarkerLocations::MARKER_CHART
            | MarkerLocations::MARKER_TABLE
            | MarkerLocations::TIMELINE_OVERVIEW,
        chart_label: Some("{marker.name}".into()),
        tooltip_label: None,
        table_label: None,
        fields: keys
            .iter()
            .map(|key| {
                let label = key.strip_suffix("_ns").unwrap_or(key);
                RuntimeSchemaMarkerField {
                    key: label.to_owned(),
                    label: label.replace('_', " "),
                    format: if key.ends_with("_ns") {
                        MarkerFieldFormat::Duration
                    } else {
                        MarkerFieldFormat::Integer
                    },
                    flags: MarkerFieldFlags::SEARCHABLE,
                }
            })
            .collect(),
        graphs: vec![],
    }
}

struct NumericMarker {
    schema: MarkerTypeHandle,
    name: StringHandle,
    category: CategoryHandle,
    fields: Fields,
}

impl Marker for NumericMarker {
    fn marker_type(&self, _: &mut Profile) -> MarkerTypeHandle {
        self.schema
    }
    fn name(&self, _: &mut Profile) -> StringHandle {
        self.name
    }
    fn category(&self, _: &mut Profile) -> CategoryHandle {
        self.category
    }
    fn string_field_value(&self, _: u32) -> StringHandle {
        unreachable!("numeric fields only")
    }
    fn number_field_value(&self, index: u32) -> f64 {
        let (key, value) = self.fields.0[index as usize];
        if key.ends_with("_ns") {
            value as f64 / 1_000_000.0
        } else {
            value as f64
        }
    }
}

/// Publish a complete, private file without overwriting a previous session.
pub(super) fn save(profile: &Profile, dir: &Path) -> ProfileResult<PathBuf> {
    fs::create_dir_all(dir).diagnose(ProfileError::Directory)?;
    let mut file = tempfile::Builder::new()
        .prefix("analyzer-")
        .tempfile_in(dir)
        .diagnose(ProfileError::Create)?;
    let path = file.path().with_extension("json");
    {
        let mut out = BufWriter::new(file.as_file_mut());
        write(profile, &mut out)?;
    }
    // Release the temporary file immediately on failure. The cached cause
    // owns only the original I/O error, not the open file or its path.
    file.persist_noclobber(&path)
        .map_err(|error| error.error)
        .diagnose(ProfileError::Publish)?;
    Ok(path)
}

pub(super) fn write(profile: &Profile, out: &mut impl Write) -> ProfileResult<()> {
    serde_json::to_writer(&mut *out, profile).ctx(ProfileError::Encode, |error| {
        let cause = error.io_error_kind().map_or_else(
            || reason!("profile.json"),
            |kind| std::io::Error::from(kind).diagnostic_or("profile.write"),
        );
        frame!("profile.encode").with_reason(cause)
    })?;
    out.flush().diagnose(ProfileError::Flush)
}
