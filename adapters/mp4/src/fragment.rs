use std::num::NonZeroU32;

use bytes::Bytes;
use mp4_formats::{fourcc::FourCC, header::BoxHeader};
use wire_codec::{ByteReader, WireDecode};

use mp4_formats::boxes::{MovieFragmentBox, SampleFlags, TrackExtendsBox, TrackRunBox};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    timeline::{IndexedSample, ticks_to_ns, u_ticks_to_ns},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentTrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone)]
pub struct TrackFragmentDefaults {
    pub track_id: u32,
    pub timescale: NonZeroU32,
    pub edit_shift_ns: i128,
    pub next_dts_ticks: u64,
    pub stsd_entry_count: u32,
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

fn add_signed_offset(base: u64, delta: i32) -> Mp4AdapterResult<u64> {
    let sum = i128::from(base) + i128::from(delta);
    u64::try_from(sum).map_err(|_| {
        Mp4AdapterError::InvalidFragment(format!(
            "trun data_offset {delta} from base {base:#x} produces negative/overflowing file offset"
        ))
    })
}

fn advance_unselected_truns(
    truns: &[TrackRunBox],
    traf_base: u64,
    default_size: u32,
) -> Mp4AdapterResult<u64> {
    let mut running_offset = traf_base;
    for trun in truns {
        let mut cursor = match trun.data_offset {
            Some(rel) => add_signed_offset(traf_base, rel)?,
            None => running_offset,
        };
        for sample in &trun.samples {
            let sz = u64::from(sample.size.unwrap_or(default_size));
            cursor = cursor.checked_add(sz).ok_or_else(|| {
                Mp4AdapterError::InvalidFragment("unselected traf offset overflow".into())
            })?;
        }
        running_offset = cursor;
    }
    Ok(running_offset)
}

/// Resolve all selected-track samples inside a `moof` box into absolute offsets and timestamps,
/// accurately maintaining `prev_traf_end` even across unselected `traf`s per ISO/IEC 14496-12 §8.8.
pub fn resolve_moof_samples(
    moof: &MovieFragmentBox,
    moof_offset: u64,
    video: Option<&mut TrackFragmentDefaults>,
    audio: Option<&mut TrackFragmentDefaults>,
    all_trex: &[TrackExtendsBox],
) -> Mp4AdapterResult<Vec<FragmentSample>> {
    let mut out = Vec::new();
    let mut prev_traf_end = moof_offset;
    // Multiple trafs can advance a track in the same moof. Expose those
    // advances to the caller only after all trafs resolve successfully.
    let mut next_video = video.as_ref().map_or(0, |t| t.next_dts_ticks);
    let mut next_audio = audio.as_ref().map_or(0, |t| t.next_dts_ticks);

    for traf in &moof.trafs {
        let traf_base = if let Some(bdo) = traf.tfhd.base_data_offset {
            bdo
        } else if traf.tfhd.default_base_is_moof() {
            moof_offset
        } else {
            prev_traf_end
        };

        let track_id = traf.tfhd.track_id;
        let trex = all_trex.iter().find(|t| t.track_id == track_id);

        let default_duration = traf
            .tfhd
            .default_sample_duration
            .or_else(|| trex.map(|t| t.default_sample_duration))
            .unwrap_or(0);
        let default_size = traf
            .tfhd
            .default_sample_size
            .or_else(|| trex.map(|t| t.default_sample_size))
            .unwrap_or(0);
        let (default_flags, default_flags_explicit) =
            if let Some(flags) = traf.tfhd.default_sample_flags {
                (flags, true)
            } else if let Some(tx) = trex {
                (
                    tx.default_sample_flags,
                    tx.default_sample_flags.to_raw() != 0,
                )
            } else {
                (SampleFlags::default(), false)
            };

        let sample_description_index = traf
            .tfhd
            .sample_description_index
            .or_else(|| trex.map(|t| t.default_sample_description_index))
            .unwrap_or(1);

        let target = if let Some(v) = video.as_deref().filter(|v| v.track_id == track_id) {
            Some((FragmentTrackKind::Video, v, &mut next_video))
        } else {
            audio
                .as_deref()
                .filter(|a| a.track_id == track_id)
                .map(|a| (FragmentTrackKind::Audio, a, &mut next_audio))
        };

        if let Some((kind, state, next_dts)) = target {
            if traf.tfhd.sample_description_index.is_some()
                || traf.truns.iter().any(|t| !t.samples.is_empty())
            {
                state.description_slot(sample_description_index)?;
            }
            if traf.tfhd.duration_is_empty() && traf.truns.is_empty() {
                prev_traf_end = traf_base;
                continue;
            }

            let mut dts_ticks: i128 = if let Some(tfdt) = traf.tfdt {
                i128::from(tfdt.base_media_decode_time)
            } else {
                i128::from(*next_dts)
            };
            let mut running_offset = traf_base;

            for trun in &traf.truns {
                let mut trun_cursor = match trun.data_offset {
                    Some(rel) => add_signed_offset(traf_base, rel)?,
                    None => running_offset,
                };
                for (idx, s) in trun.samples.iter().enumerate() {
                    let dur = s.duration.unwrap_or(default_duration);
                    let size = s.size.unwrap_or(default_size);
                    let (flags, explicit) = if let Some(f) = s.flags {
                        (f, true)
                    } else if idx == 0
                        && let Some(ff) = trun.first_sample_flags
                    {
                        (ff, true)
                    } else {
                        (default_flags, default_flags_explicit)
                    };

                    let dts_ns = ticks_to_ns(dts_ticks, state.timescale) + state.edit_shift_ns;
                    let clock = media_core::sample::SampleClock {
                        timescale: state.timescale,
                        dts: u64::try_from(dts_ticks).map_err(|_| {
                            Mp4AdapterError::InvalidFragment("fragment decode time overflow".into())
                        })?,
                        composition_offset: s.composition_time_offset.unwrap_or(0),
                        duration: dur,
                    };
                    let pts_ns = ticks_to_ns(clock.pts(), state.timescale) + state.edit_shift_ns;
                    let duration_ns = u_ticks_to_ns(u64::from(dur), state.timescale);

                    let next_cursor =
                        trun_cursor.checked_add(u64::from(size)).ok_or_else(|| {
                            Mp4AdapterError::InvalidFragment("trun sample offset overflow".into())
                        })?;

                    out.push(FragmentSample {
                        kind,
                        sample: IndexedSample {
                            clock,
                            file_offset: trun_cursor,
                            size,
                            dts_ns,
                            pts_ns,
                            duration_ns,
                            is_sync: flags.is_sync(),
                            sample_description_index,
                        },
                        flags_explicit: explicit,
                    });

                    trun_cursor = next_cursor;
                    dts_ticks += i128::from(dur);
                }
                running_offset = trun_cursor;
            }

            *next_dts = u64::try_from(dts_ticks).map_err(|_| {
                Mp4AdapterError::InvalidFragment("fragment decode time overflow".into())
            })?;
            prev_traf_end = running_offset;
        } else {
            prev_traf_end = advance_unselected_truns(&traf.truns, traf_base, default_size)?;
        }
    }

    out.sort_by_key(|s| s.sample.dts_ns);
    if let Some(track) = video {
        track.next_dts_ticks = next_video;
    }
    if let Some(track) = audio {
        track.next_dts_ticks = next_audio;
    }
    Ok(out)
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
    let mut reader = ByteReader::from_slice(moof_payload);
    let mut total_samples = 0usize;
    while reader.has_remaining() {
        let Ok(hdr) = BoxHeader::decode(&mut reader) else {
            break;
        };
        let payload_len = match hdr.payload_size {
            Some(sz) => match usize::try_from(sz) {
                Ok(n) if n <= reader.remaining() => n,
                _ => break,
            },
            None => reader.remaining(),
        };
        let Ok(mut sub) = reader.split_sub_reader(payload_len) else {
            break;
        };
        if hdr.box_type != FourCC::TRAF {
            continue;
        }
        while sub.has_remaining() {
            let Ok(child_hdr) = BoxHeader::decode(&mut sub) else {
                break;
            };
            let child_len = match child_hdr.payload_size {
                Some(sz) => match usize::try_from(sz) {
                    Ok(n) if n <= sub.remaining() => n,
                    _ => break,
                },
                None => sub.remaining(),
            };
            let Ok(mut trun_sub) = sub.split_sub_reader(child_len) else {
                break;
            };
            if child_hdr.box_type == FourCC::TRUN && trun_sub.remaining() >= 8 {
                let _version_flags = trun_sub.read_u32_be()?;
                let sample_count = trun_sub.read_u32_be()? as usize;
                total_samples = total_samples.checked_add(sample_count).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof sample count overflow".into())
                })?;
                if total_samples > max_samples {
                    return Err(Mp4AdapterError::InvalidFragment(format!(
                        "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
                    )));
                }
            }
        }
    }
    Ok(())
}
