use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU32,
};

use bytes::Bytes;

use mp4_formats::{fourcc::FourCC, mp4_box::Mp4Box};
use wire_codec::WireDecode;

use mp4_formats::boxes::{MovieFragmentBox, TrackExtendsBox};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    inventory::unsupported_essential_group,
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
    pub flags_explicit: bool,
}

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
    resolve_moof_samples_with_subtitle(moof, moof_offset, video, audio, None, all_trex)
}

pub(crate) fn resolve_moof_samples_with_subtitle(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    video: Option<&mut TrackFragmentDefaults>,
    audio: Option<&mut TrackFragmentDefaults>,
    subtitle: Option<&mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
) -> Mp4AdapterResult<Vec<FragmentSample>> {
    Ok(
        resolve_moof_samples_indexed(moof, moof_offset, video, audio, subtitle, all_trex)?
            .into_iter()
            .map(|(fs, _, _)| fs)
            .collect(),
    )
}

/// Same as [`resolve_moof_samples_with_subtitle`], preserving each sample's originating
/// `(traf_index, sample_in_traf)` across `dts_ns` sorting so `senc` entries bind 1:1.
pub(crate) fn resolve_moof_samples_indexed(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    video: Option<&mut TrackFragmentDefaults>,
    audio: Option<&mut TrackFragmentDefaults>,
    subtitle: Option<&mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
) -> Mp4AdapterResult<Vec<(FragmentSample, usize, usize)>> {
    let mut selected = [video, audio, subtitle];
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
    resolve_selected_samples(moof, moof_offset, selected, std::iter::empty(), all_trex)
}

/// Track selection must account for all essential groups before resolving runs,
/// preserving `(traf_index, sample_in_traf)` across `dts_ns` sorting so `senc` entries bind 1:1.
pub(crate) fn resolve_selected_samples<'a>(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    selected: [Option<&'a mut TrackFragmentDefaults>; 3],
    alternates: impl Iterator<Item = &'a mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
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
        |record, traf_index, sample_in_traf| {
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
                    flags_explicit: record.flags_explicit,
                },
                traf_index,
                sample_in_traf,
            ));
        },
    )?;
    out.sort_by_key(|(s, _, _)| s.sample.dts_ns);
    for track in selected
        .into_iter()
        .flatten()
        .chain(alternates.into_values())
    {
        if let Some(&ticks) = next.advances.get(&track.track_id) {
            track.next_dts_ticks = ticks;
        }
    }
    Ok(out)
}

/// Locate a sample without requiring a supported description. A hole in
/// an earlier run invalidates decoding history, even after offsets recover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackSample {
    pub track_id: u32,
    pub sample: IndexedSample,
    pub flags_explicit: bool,
    pub after_gap: bool,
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
    pub samples: Vec<TrackSample>,
    /// First failure per affected traf. Bound diagnostics even when one
    /// invalid offset propagates to thousands of subsequent samples.
    pub issues: Vec<FragmentIssue>,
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
    let moof = decode_moof(payload, MAX_FILE_FRAGMENT_SAMPLES)?;
    for (id, kind) in essential_groups(&moof) {
        if let Some(track) = tracks.get_mut(&id) {
            track.unsupported_essential_group.get_or_insert(kind);
        }
    }
    let mut samples = Vec::new();
    let resolved = resolve_layout(
        &moof,
        moof_offset,
        all_trex,
        |id| tracks.get(&id),
        |_| None,
        false,
        |item, _, _| samples.push(item),
    )?;
    for (id, ticks) in resolved.advances {
        if let Some(track) = tracks.get_mut(&id) {
            track.next_dts_ticks = ticks;
        }
    }
    samples.sort_by_key(|s| s.sample.dts_ns);
    Ok(FragmentIndex {
        declared_counts: crate::inventory::counts_from_moof(&moof),
        samples,
        issues: resolved.issues,
        trailing_gaps: resolved.gaps,
    })
}

#[derive(Default)]
struct Layout {
    advances: HashMap<u32, Option<u64>>,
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
    mut emit: impl FnMut(TrackSample, usize, usize),
) -> Mp4AdapterResult<Layout> {
    let mut prev_traf_end = Some(moof_offset);
    let mut layout = Layout::default();
    for (traf_index, traf) in moof.trafs.iter().enumerate() {
        let header = &traf.tfhd;
        let track_id = header.track_id;
        // Keep walking excluded byte extents for siblings with an implicit base.
        let state = track(track_id).filter(|t| t.unsupported_essential_group.is_none());
        // A pending fallback needs its own implicit clock, even after an empty
        // traf with just tfdt. It does not emit samples or gate playback.
        let clock = state.or_else(|| alternate(track_id));
        let trex = all_trex.iter().find(|t| t.track_id == track_id);
        let base = header
            .base_data_offset
            .or_else(|| header.default_base_is_moof().then_some(moof_offset))
            .or(prev_traf_end);
        let mut cursor = base;
        let default_duration = header
            .default_sample_duration
            .or_else(|| trex.map(|t| t.default_sample_duration));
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
        let mut dts = traf.tfdt.map(|t| t.base_media_decode_time).or_else(|| {
            layout
                .advances
                .get(&track_id)
                .copied()
                .unwrap_or_else(|| clock.and_then(|t| t.next_dts_ticks))
        });
        let mut sample_in_traf = 0usize;
        for (run_index, trun) in traf.truns.iter().enumerate() {
            if let Some(rel) = trun.data_offset {
                cursor = base.and_then(|n| n.checked_add_signed(i64::from(rel)));
            }
            for (idx, s) in trun.samples.iter().enumerate() {
                // Offset and clock can fail and recover independently. An
                // unselected traf still supplies the next implicit base.
                let start = cursor;
                let size = s.size.or(default_size);
                cursor = start
                    .zip(size)
                    .and_then(|(n, len)| n.checked_add(u64::from(len)));
                let current = dts;
                let duration = s.duration.or(default_duration);
                dts = current
                    .zip(duration)
                    .and_then(|(t, n)| t.checked_add(u64::from(n)));
                let problem = if size.is_none() {
                    Some("missing sample size")
                } else if cursor.is_none() {
                    Some("unresolved or overflowing data offset")
                } else if state.is_some() && duration.is_none() {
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
                    if strict && state.is_some() {
                        return Err(Mp4AdapterError::FragmentLayout(issue));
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
                    duration: duration.expect("checked duration"),
                };
                emit(
                    TrackSample {
                        track_id,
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
                        after_gap: layout.gaps.remove(&track_id),
                    },
                    traf_index,
                    sample_in_traf,
                );
                sample_in_traf += 1;
            }
        }
        if clock.is_some() {
            layout.advances.insert(track_id, dts);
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
