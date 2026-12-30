use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    num::NonZeroU32,
    sync::Arc,
};

use bytes::Bytes;

use mp4_formats::{
    boxes::{MovieFragmentBox, TrackExtendsBox, TrackFragmentHeaderBox, TrunSample},
    fourcc::FourCC,
    mp4_box::Mp4Box,
};
use wire_codec::WireDecode;

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::{
        SampleSapGroups, SampleVisualGroups, VisualGroupDefaults, unsupported_essential_group,
    },
    timeline::{IndexedSample, ticks_to_ns, u_ticks_to_ns},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentTrackKind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Debug, Clone)]
pub struct TrackFragmentDefaults {
    pub track_id: u32,
    pub timescale: NonZeroU32,
    pub edit_shift_ns: i128,
    /// Lost clocks stay unknown until the next explicit tfdt.
    pub next_dts_ticks: Option<u64>,
    pub stsd_entry_count: u32,
    /// A required transformation discovered in stbl or any traf of this initialization.
    pub unsupported_essential_group: Option<FourCC>,
}

impl TrackFragmentDefaults {
    pub(crate) fn description_slot(&self, index: u32) -> Mp4AdapterResult<usize> {
        if index == 0 || index > self.stsd_entry_count {
            return Err(Mp4AdapterError::InvalidSampleTable(format!(
                "track {} sample_description_index {index} out of range 1..={}",
                self.track_id, self.stsd_entry_count
            )));
        }
        Ok((index - 1) as usize)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentSample {
    pub kind: FragmentTrackKind,
    pub sample: IndexedSample,
}

/// The duration selected for one sample, in the track's media timescale.
/// A present zero wins just like any other value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleDuration {
    /// The sample's own `trun` entry.
    Sample(u32),
    /// The enclosing `traf`'s `tfhd.default_sample_duration`.
    Fragment(u32),
    /// The matching `trex.default_sample_duration`. The index is zero-based
    /// in the initialization's `all_trex` slice supplied to this resolution.
    Track { trex: usize, ticks: u32 },
    /// Neither the sample nor its fragment declares a duration, and the
    /// supplied initialization has no matching track default.
    Missing,
}

impl SampleDuration {
    // Resolve the inherited value once per traf, even for large runs.
    fn inherited(
        header: &TrackFragmentHeaderBox,
        track: Option<(usize, &TrackExtendsBox)>,
    ) -> Self {
        if let Some(ticks) = header.default_sample_duration {
            Self::Fragment(ticks)
        } else if let Some((trex, defaults)) = track {
            Self::Track {
                trex,
                ticks: defaults.default_sample_duration,
            }
        } else {
            Self::Missing
        }
    }

    fn resolve(self, sample: &TrunSample) -> Self {
        sample.duration.map_or(self, Self::Sample)
    }

    /// The effective duration. Zero is distinct from an absent declaration.
    pub fn ticks(self) -> Option<u32> {
        match self {
            Self::Sample(ticks) | Self::Fragment(ticks) | Self::Track { ticks, .. } => Some(ticks),
            Self::Missing => None,
        }
    }
}

/// One duration use in the caller's input and initialization. The zero-based
/// indices address the original `moof.trafs[traf].truns[run].samples[sample]`,
/// before filtering and DTS sorting. A failed layout can still locate the
/// sample's bytes, decode time, or duration independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DurationBinding {
    pub moof_offset: u64,
    pub track_id: u32,
    pub traf: usize,
    pub run: usize,
    pub sample: usize,
    pub timescale: NonZeroU32,
    /// Decode time before this row advances the clock. A lost clock stays
    /// unknown even if this row has an explicit duration.
    pub dts_ticks: Option<u64>,
    pub duration: SampleDuration,
    /// Start of the sample when known, even if its end overflows.
    pub file_offset: Option<u64>,
    /// Declared size in bytes, independent of whether its start is known.
    pub size: Option<u32>,
}

/// Layout outcome for the same sample as a [`DurationBinding`]. Success
/// describes this row only and does not imply commitment of the fragment.
/// A later traf can precede this row in decode order. In that case use
/// [`FragmentIndex::samples`] for the final positions of clock discontinuities.
pub type FragmentRowResult<'a> = Result<&'a TrackSample, &'a FragmentIssue>;

// A constraint in a later traf applies to the entire track, including earlier
// runs in this moof. Record it before resolving offsets or advancing clocks.
pub(crate) fn essential_groups(moof: &MovieFragmentBox) -> impl Iterator<Item = (u32, FourCC)> {
    moof.trafs
        .iter()
        .filter_map(|traf| Some((traf.tfhd.track_id, unsupported_essential_group(&traf.sgpd)?)))
}

/// Resolve all selected-track samples inside a `moof` box into absolute offsets and timestamps,
/// accurately maintaining `prev_traf_end` even across unselected `traf`s per ISO/IEC 14496-12 §8.8.
/// An unsupported essential group disables the track for this initialization
/// even if layout fails. Decode clocks advance only on success.
pub fn resolve_moof_samples(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    video: Option<&mut TrackFragmentDefaults>,
    audio: Option<&mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
) -> Mp4AdapterResult<Vec<FragmentSample>> {
    resolve_moof_samples_with_durations(moof, moof_offset, video, audio, all_trex, |_, _| {})
}

/// Observe each selected sample's duration together with the actual layout
/// result, in syntax order. These are local decisions, including the first
/// failing row. A later error still rolls back all decode clock advances.
/// The observer borrows the result and controls how much evidence to retain.
pub fn resolve_moof_samples_with_durations(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    video: Option<&mut TrackFragmentDefaults>,
    audio: Option<&mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
    on_duration: impl FnMut(DurationBinding, FragmentRowResult<'_>),
) -> Mp4AdapterResult<Vec<FragmentSample>> {
    let mut selected = [video, audio, None];
    for (id, kind) in essential_groups(moof) {
        if let Some(track) = selected.iter_mut().flatten().find(|t| t.track_id == id) {
            track.unsupported_essential_group.get_or_insert(kind);
        }
    }
    let tracks = || selected.iter().filter_map(Option::as_deref);
    if let Some(track) = tracks().next()
        && let Some(grouping_type) = track.unsupported_essential_group
        && tracks().all(|t| t.unsupported_essential_group.is_some())
    {
        return Err(Mp4AdapterError::UnsupportedEssentialGroup {
            track_id: track.track_id,
            grouping_type,
        });
    }
    let resolved = resolve_selected_samples(
        moof,
        moof_offset,
        selected,
        std::iter::empty(),
        all_trex,
        on_duration,
    )?;
    Ok(resolved.into_iter().map(|(sample, _, _)| sample).collect())
}

/// Track selection must account for all essential groups before resolving runs,
/// preserving `(traf_index, sample_in_traf)` across `dts_ns` sorting so `senc` entries bind 1:1.
pub(crate) fn resolve_selected_samples<'a>(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    selected: [Option<&'a mut TrackFragmentDefaults>; 3],
    alternates: impl Iterator<Item = &'a mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
    mut on_duration: impl FnMut(DurationBinding, FragmentRowResult<'_>),
) -> Mp4AdapterResult<Vec<(FragmentSample, usize, usize)>> {
    let alternates: HashMap<_, _> = alternates.map(|track| (track.track_id, track)).collect();
    let tracks = || selected.iter().filter_map(Option::as_deref);
    let mut out = Vec::new();
    let video_id = selected[0].as_ref().map(|v| v.track_id);
    let audio_id = selected[1].as_ref().map(|a| a.track_id);
    let sub_id = selected[2].as_ref().map(|s| s.track_id);
    let next = resolve_layout(
        moof,
        moof_offset,
        all_trex,
        |id| tracks().find(|t| t.track_id == id),
        |id| alternates.get(&id).map(|t| &**t),
        true,
        |binding, row, sample_in_traf, _| {
            on_duration(binding, row);
            let Ok(record) = row else { return };

            let kind = if video_id == Some(record.track_id) {
                FragmentTrackKind::Video
            } else if audio_id == Some(record.track_id) {
                FragmentTrackKind::Audio
            } else {
                debug_assert_eq!(sub_id, Some(record.track_id));
                FragmentTrackKind::Subtitle
            };
            out.push((
                FragmentSample {
                    kind,
                    sample: record.sample,
                },
                binding.traf,
                sample_in_traf,
            ));
        },
    )?;
    out.sort_by(|a, b| decode_order(&a.0.sample, &b.0.sample));
    for track in selected
        .into_iter()
        .flatten()
        .chain(alternates.into_values())
    {
        if let Some(advance) = next.advances.get(&track.track_id) {
            track.next_dts_ticks = advance.next;
        }
    }
    Ok(out)
}

/// Locate a sample without requiring a supported description. A hole in
/// an earlier run invalidates decoding history, even after offsets recover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSample {
    pub track_id: u32,
    /// Zero-based row before sorting. Within a fragment this counts every
    /// observed layout result, including errors, but not unselected tracks.
    /// For a flat track it is the original sample table index.
    pub source_row: usize,
    pub sample: IndexedSample,
    pub flags_explicit: bool,
    /// First readable sample after a lost row or an overlapping decode interval.
    pub after_gap: bool,
    /// Visual properties bound to the original row before filtering or sorting.
    pub visual_group: Option<Arc<SampleVisualGroups>>,
    /// 'sap ' mappings in the sample's original traf order. Neither group
    /// membership nor SAP type overrides sample flags or codec evidence.
    pub sap: Option<SampleSapGroups>,
}

#[derive(Debug, thiserror::Error)]
#[error("track {track_id}, traf {traf}, trun {run}, sample {sample}: {reason}")]
pub struct FragmentIssue {
    pub track_id: u32,
    pub traf: usize,
    pub run: usize,
    pub sample: usize,
    pub reason: &'static str,
}

#[derive(Debug, Default)]
pub struct FragmentIndex {
    /// Per-traf declarations, including runs whose payload cannot be located.
    pub declared_counts: Vec<(u32, u64)>,
    /// A dynamic grouping conflicts with a static property in an entry of
    /// this track. This affects the entire initialization.
    pub visual_group_conflicts: Vec<(u32, FourCC)>,
    pub samples: Vec<TrackSample>,
    /// First failure per affected traf. Bound diagnostics even when one
    /// invalid offset propagates to thousands of subsequent samples.
    pub issues: Vec<FragmentIssue>,
    /// A track can lose continuity even without a following row in this moof.
    pub trailing_gaps: HashSet<u32>,
}

/// Resolve the same layout as playback. A local failure is recoverable
/// when later samples independently establish both their offset and clock.
pub fn index_fragment(
    payload: Bytes,
    moof_offset: u64,
    tracks: &mut HashMap<u32, TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
) -> Mp4AdapterResult<FragmentIndex> {
    index_fragment_with_durations(payload, moof_offset, tracks, all_trex, |_, _| {})
}

/// Observe every tracked sample in syntax order, including failures beyond
/// the first per `traf` retained by [`FragmentIndex::issues`]. No observation
/// is made for an unselected track or if the fragment cannot be decoded.
/// The observer can retain just the rows it needs, without expanding the index.
pub fn index_fragment_with_durations(
    payload: Bytes,
    moof_offset: u64,
    tracks: &mut HashMap<u32, TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
    on_duration: impl FnMut(DurationBinding, FragmentRowResult<'_>),
) -> Mp4AdapterResult<FragmentIndex> {
    let moof = decode_moof(payload, MAX_FILE_FRAGMENT_SAMPLES)?;
    index_decoded_fragment(&moof, moof_offset, tracks, all_trex, None, on_duration)
}

/// Inspect visual mappings and retain the very same parsed fragment for
/// other sample auxiliary data. The caller chooses the initialization.
pub fn index_fragment_with_visual_groups(
    payload: Bytes,
    moof_offset: u64,
    tracks: &mut HashMap<u32, TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
    groups: &HashMap<u32, VisualGroupDefaults>,
    on_duration: impl FnMut(DurationBinding, FragmentRowResult<'_>),
) -> Mp4AdapterResult<(FragmentIndex, MovieFragmentBox)> {
    let moof = decode_moof(payload, MAX_FILE_FRAGMENT_SAMPLES)?;
    let index = index_decoded_fragment(
        &moof,
        moof_offset,
        tracks,
        all_trex,
        Some(groups),
        on_duration,
    )?;
    Ok((index, moof))
}

fn index_decoded_fragment(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    tracks: &mut HashMap<u32, TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
    groups: Option<&HashMap<u32, VisualGroupDefaults>>,
    mut on_duration: impl FnMut(DurationBinding, FragmentRowResult<'_>),
) -> Mp4AdapterResult<FragmentIndex> {
    for (id, kind) in essential_groups(moof) {
        if let Some(track) = tracks.get_mut(&id) {
            track.unsupported_essential_group.get_or_insert(kind);
        }
    }
    let mut samples = Vec::new();
    let mut visual_group_conflicts = Vec::new();
    let mut active = None;
    let mut resolved = resolve_layout(
        moof,
        moof_offset,
        all_trex,
        |id| tracks.get(&id),
        |_| None,
        false,
        |binding, row, sample_in_traf, after_gap| {
            on_duration(binding, row);
            if sample_in_traf == 0 {
                active = groups
                    .and_then(|g| g.get(&binding.track_id))
                    .map(|g| g.fragment(&moof.trafs[binding.traf]));
                if let Some(kind) = active.as_ref().and_then(|g| g.track_conflict()) {
                    visual_group_conflicts.push((binding.track_id, kind));
                }
            }
            // Advance even when this sample will not survive indexing.
            let visual_group = active.as_mut().and_then(|g| g.next_sample());
            if let Ok(item) = row {
                samples.push(TrackSample {
                    after_gap,
                    visual_group,
                    sap: active.as_ref().and_then(|g| g.sample_sap()),
                    ..*item
                });
            }
        },
    )?;
    samples.sort_by(|a, b| decode_order(&a.sample, &b.sample));
    // Multiple trafs of one track may be stored out of decode order.
    // Only an actual overlap in that order breaks the indexed history.
    if !resolved.overlaps.is_empty() {
        for row in &mut samples {
            if let Some(next) = resolved.overlaps.get_mut(&row.track_id) {
                let clock = row.sample.clock;
                row.after_gap |= next.is_some_and(|end| clock.dts < end);
                *next = clock.dts.checked_add(u64::from(clock.duration));
            }
        }
    }
    for (id, advance) in resolved.advances {
        if let Some(track) = tracks.get_mut(&id) {
            track.next_dts_ticks = advance.next;
        }
    }
    Ok(FragmentIndex {
        declared_counts: crate::inventory::counts_from_moof(moof),
        visual_group_conflicts,
        samples,
        issues: resolved.issues,
        trailing_gaps: resolved.gaps,
    })
}

// Track timescales can exceed 1 GHz. Retain the fractional nanosecond
// on ties so two contiguous samples in reverse byte order cannot look
// like a rollback. Edit shifts are already included in the integer part.
fn decode_order(a: &IndexedSample, b: &IndexedSample) -> Ordering {
    a.dts_ns.cmp(&b.dts_ns).then_with(|| {
        // Both remainders and denominators fit u32, so each cross product fits u64.
        let fraction = |row: &IndexedSample| {
            let scale = u64::from(row.clock.timescale.get());
            (row.clock.dts % scale * 1_000_000_000 % scale, scale)
        };
        let (x, xs) = fraction(a);
        let (y, ys) = fraction(b);
        (x * ys).cmp(&(y * xs))
    })
}

// In a multi-traf moof a new anchor can be earlier than the last
// sample's start (check in DTS order), or inside its duration (a cut).
struct Advance {
    last: Option<u64>,
    next: Option<u64>,
}

#[derive(Default)]
struct Layout {
    advances: HashMap<u32, Advance>,
    // Only allocated for tracks whose trafs need a check after DTS sorting.
    overlaps: HashMap<u32, Option<u64>>,
    issues: Vec<FragmentIssue>,
    gaps: HashSet<u32>,
}

fn resolve_layout<'a>(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    all_trex: &[TrackExtendsBox],
    track: impl Fn(u32) -> Option<&'a TrackFragmentDefaults>,
    alternate: impl Fn(u32) -> Option<&'a TrackFragmentDefaults>,
    strict: bool,
    mut visit: impl FnMut(DurationBinding, FragmentRowResult<'_>, usize, bool),
) -> Mp4AdapterResult<Layout> {
    let mut prev_traf_end = Some(moof_offset);
    let mut layout = Layout::default();
    let mut observed_rows = 0;
    for (traf_index, traf) in moof.trafs.iter().enumerate() {
        let header = &traf.tfhd;
        let track_id = header.track_id;
        // Keep walking excluded byte extents for siblings with an implicit base.
        let state = track(track_id).filter(|t| t.unsupported_essential_group.is_none());
        // A pending fallback needs its own implicit clock, even after an empty
        // traf with just tfdt. It does not emit samples or gate playback.
        let clock = state.or_else(|| alternate(track_id));
        let track_defaults = all_trex
            .iter()
            .enumerate()
            .find(|(_, t)| t.track_id == track_id);
        let trex = track_defaults.map(|(_, t)| t);
        let base = header
            .base_data_offset
            .or_else(|| header.default_base_is_moof().then_some(moof_offset))
            .or(prev_traf_end);
        let mut cursor = base;
        let default_duration = SampleDuration::inherited(header, track_defaults);
        let default_size = header
            .default_sample_size
            .or_else(|| trex.map(|t| t.default_sample_size));
        let default_flags = header.default_sample_flags.or_else(|| {
            trex.map(|t| t.default_sample_flags)
                .filter(|f| f.to_raw() != 0)
        });
        let sample_description_index = header
            .sample_description_index
            .or_else(|| trex.map(|t| t.default_sample_description_index))
            .unwrap_or(1);

        if strict
            && let Some(state) = state
            && (header.sample_description_index.is_some()
                || traf.truns.iter().any(|t| !t.samples.is_empty()))
        {
            state.description_slot(sample_description_index)?;
        }
        if header.duration_is_empty() && traf.truns.is_empty() {
            prev_traf_end = base;
            continue;
        }
        let prior = layout.advances.get(&track_id);
        let previous = prior.and_then(|a| a.last);
        let expected = prior.map_or_else(|| clock.and_then(|t| t.next_dts_ticks), |a| a.next);
        let mut dts = traf.tfdt.map(|t| t.base_media_decode_time).or(expected);
        // ISO/IEC 14496-12:2026 §8.8.12.1. A later tfdt may extend
        // the preceding sample (even a zero-duration one). An earlier
        // anchor overlaps it. Keep the exact new clock for inspection,
        // but never carry decoder history across the overlap. A traf
        // with only tfdt can establish this boundary without a sample.
        let mut local_overlap = false;
        if let (Some(state), Some(start), Some(end)) = (state, dts, expected)
            && start < end
        {
            if moof.trafs.len() > 1
                && (prior.is_none() || previous.is_some())
                && traf.truns.iter().any(|r| !r.samples.is_empty())
            {
                // Report the local decision in syntax order. An earlier
                // traf may follow, so place the actual cut after sorting.
                // Keep physical gaps and sample-less anchors independent.
                local_overlap = previous.is_none_or(|last| start >= last);
                layout
                    .overlaps
                    .entry(track_id)
                    .or_insert(state.next_dts_ticks);
            } else {
                layout.gaps.insert(track_id);
            }
        }
        let mut last = None;
        let mut run_start = 0usize;
        for (run_index, trun) in traf.truns.iter().enumerate() {
            if let Some(rel) = trun.data_offset {
                cursor = base.and_then(|n| n.checked_add_signed(i64::from(rel)));
            }
            for (idx, s) in trun.samples.iter().enumerate() {
                let sample_in_traf = run_start + idx;
                // Offset and clock can fail and recover independently. An
                // unselected traf still supplies the next implicit base.
                let start = cursor;
                let size = s.size.or(default_size);
                cursor = start
                    .zip(size)
                    .and_then(|(n, len)| n.checked_add(u64::from(len)));
                let current = dts;
                last = current;
                let duration = default_duration.resolve(s);
                dts = current
                    .zip(duration.ticks())
                    .and_then(|(t, n)| t.checked_add(u64::from(n)));
                let decision = |state: &TrackFragmentDefaults| DurationBinding {
                    moof_offset,
                    track_id,
                    traf: traf_index,
                    run: run_index,
                    sample: idx,
                    timescale: state.timescale,
                    dts_ticks: current,
                    duration,
                    file_offset: start,
                    size,
                };
                let problem = if size.is_none() {
                    Some("missing sample size")
                } else if cursor.is_none() {
                    Some("unresolved or overflowing data offset")
                } else if state.is_some() && duration == SampleDuration::Missing {
                    Some("missing sample duration")
                } else if state.is_some() && dts.is_none() {
                    Some("unresolved or overflowing decode time")
                } else {
                    None
                };
                if let Some(reason) = problem {
                    let issue = FragmentIssue {
                        track_id,
                        traf: traf_index,
                        run: run_index,
                        sample: idx,
                        reason,
                    };
                    if let Some(state) = state {
                        visit(decision(state), Err(&issue), sample_in_traf, false);
                        if strict {
                            return Err(Mp4AdapterError::FragmentLayout(issue));
                        }
                    }
                    if layout.issues.last().is_none_or(|e| e.traf != traf_index) {
                        layout.issues.push(issue);
                    }
                    layout.gaps.insert(track_id);
                    continue;
                }
                let Some(state) = state else { continue };
                let flags = s
                    .flags
                    .or(if idx == 0 {
                        trun.first_sample_flags
                    } else {
                        None
                    })
                    .or(default_flags);
                let clock = media_core::sample::SampleClock {
                    timescale: state.timescale,
                    dts: current.expect("checked decode time"),
                    composition_offset: s.composition_time_offset.unwrap_or(0),
                    duration: duration.ticks().expect("checked duration"),
                };
                let after_gap = layout.gaps.remove(&track_id);
                visit(
                    decision(state),
                    Ok(&TrackSample {
                        track_id,
                        source_row: observed_rows + sample_in_traf,
                        sample: IndexedSample {
                            clock,
                            file_offset: start.expect("checked data offset"),
                            size: size.expect("checked size"),
                            dts_ns: ticks_to_ns(i128::from(clock.dts), state.timescale)
                                + state.edit_shift_ns,
                            pts_ns: ticks_to_ns(clock.pts(), state.timescale) + state.edit_shift_ns,
                            duration_ns: u_ticks_to_ns(u64::from(clock.duration), state.timescale),
                            is_sync: flags.unwrap_or_default().is_sync(),
                            sample_description_index,
                        },
                        flags_explicit: flags.is_some(),
                        after_gap: after_gap || (local_overlap && sample_in_traf == 0),
                        visual_group: None,
                        sap: None,
                    }),
                    sample_in_traf,
                    after_gap,
                );
            }
            run_start += trun.samples.len();
        }
        if state.is_some() {
            observed_rows += run_start;
        }
        // Commit the end of the last sample in decode order, not the
        // largest duration end. A recovered short row may itself end
        // before the preceding overlapping row. Never hide a lost clock.
        let earlier = dts.is_some() && last.zip(previous).is_some_and(|(a, b)| a < b);
        if clock.is_some() && !earlier {
            layout
                .advances
                .insert(track_id, Advance { last, next: dts });
        }
        prev_traf_end = cursor;
    }
    Ok(layout)
}

// A seekable recording can have longer fragments than a low-latency live session.
pub(crate) const MAX_FILE_FRAGMENT_SAMPLES: usize = 1_000_000;

pub(crate) fn decode_moof(
    payload: Bytes,
    max_samples: usize,
) -> Mp4AdapterResult<MovieFragmentBox> {
    precheck_moof_sample_limit(&payload, max_samples)?;
    Ok(MovieFragmentBox::decode_exact(payload)?)
}

/// Pre-scan raw `moof` child boxes (`traf` -> `trun`) before `MovieFragmentBox::decode_exact` so
/// zero-field `trun` boxes with huge `sample_count` cannot amplify allocations before checking
/// `max_samples_per_fragment`.
fn precheck_moof_sample_limit(moof_payload: &[u8], max_samples: usize) -> Mp4AdapterResult<()> {
    let total_samples = Mp4Box::declared_samples_in(FourCC::MOOF, moof_payload);
    if total_samples > max_samples {
        return Err(Mp4AdapterError::InvalidFragment(format!(
            "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
        )));
    }
    Ok(())
}
