//! Copy a sample range to a seekable movie. Box offsets, sample tables and
//! track edits are owned by the same muxer that writes client recordings.

use std::{
    io::{Seek, Write},
    num::NonZeroU64,
    ops::RangeInclusive,
};

use codec_common::audio::{AudioConfig, AudioPresentation};
use media_core::MediaFrame as Encoded;
use mp4_adapter::mux::{Mp4Muxer, RemuxSample};

use super::ExportRange;
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, FrameId, FrameKind, TrackKind,
    ingest::mp4::Mp4Record,
};

fn missing() -> AnalyzerError {
    AnalyzerError::InvalidRange("MP4 sample has no source clock or effective configuration".into())
}

/// Bound preview work to indexed track ranges, even when one mdat spans the
/// entire recording. One output track must not mix different input tracks.
pub(super) fn plan(
    session: &AnalysisSession,
    range: RangeInclusive<usize>,
) -> AnalyzerResult<usize> {
    let mut video = false;
    let mut audio = false;
    let mut configs = 0;
    for track in &session.tracks {
        let ids = session.track_frames(track.id);
        let begin = ids.partition_point(|id| (id.0 as usize) < *range.start());
        let end = ids.partition_point(|id| id.0 as usize <= *range.end());
        let mut samples = ids.range(begin..end).filter_map(|id| {
            let f = session.frame(*id)?;
            (f.kind != FrameKind::Config).then_some(f.id)
        });
        let Some(first) = samples.next() else {
            continue;
        };
        let last = samples.next_back().unwrap_or(first);
        let seen = match track.kind {
            TrackKind::Video => &mut video,
            TrackKind::Audio => &mut audio,
            _ => continue,
        };
        if *seen {
            return Err(AnalyzerError::InvalidRange(format!(
                "multiple {:?} tracks in this range, choose a range within one initialization",
                track.kind
            )));
        }
        *seen = true;
        let config = |id| {
            session
                .mp4_record(id)
                .and_then(|r| r.config)
                .ok_or_else(missing)
        };
        let first_cfg = config(first)?;
        let last_cfg = config(last)?;
        let all = session.track_configs(track.id);
        configs +=
            all.partition_point(|&id| id <= last_cfg) - all.partition_point(|&id| id < first_cfg);
    }
    if !video && !audio {
        return Err(AnalyzerError::InvalidRange(
            "select at least one encoded MP4 sample".into(),
        ));
    }
    Ok(configs)
}

#[derive(Default)]
struct OutputTrack {
    active: Option<FrameId>,
    last_dts: Option<u64>,
}

/// An edit starts at the original track origin. Move that interval to the
/// selected first packet, and let the muxer cap it at the new end.
fn clip_edit(record: &Mp4Record, rate: u32) -> AnalyzerResult<Option<AudioPresentation>> {
    let Some(edit) = record.presentation else {
        return Ok(None);
    };
    let start = record.sample_offset(rate).ok_or_else(missing)?;
    let played = start.saturating_sub(edit.skip_samples);
    let skip_samples = edit.skip_samples.saturating_sub(start);
    let play_samples = edit
        .play_samples
        .map(|n| {
            NonZeroU64::new(n.get().saturating_sub(played)).ok_or_else(|| {
                AnalyzerError::InvalidRange(
                    "audio starts past the end of its presentation edit".into(),
                )
            })
        })
        .transpose()?;
    Ok(Some(AudioPresentation {
        skip_samples,
        play_samples,
    }))
}

pub(super) fn emit(
    session: &AnalysisSession,
    range: ExportRange,
    output: &mut (impl Write + Seek),
) -> AnalyzerResult<usize> {
    let mut mux = Mp4Muxer::new(output);
    let mut video = OutputTrack::default();
    let mut audio = OutputTrack::default();
    for frame in session.frames.range(range.start_frame..=range.end_frame) {
        let track = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => &mut video,
            FrameKind::Audio => &mut audio,
            _ => continue,
        };
        let record = session.mp4_record(frame.id).ok_or_else(missing)?;
        let cfg = record.config.ok_or_else(missing)?;
        let config = session.mp4_config(frame.id).ok_or_else(missing)?;
        let clock = record.clock().ok_or_else(missing)?;
        if track.last_dts.is_some_and(|last| record.dts_ns < last) {
            return Err(AnalyzerError::InvalidRange(format!(
                "DTS rollback at frame #{}, select one continuous interval",
                frame.index
            )));
        }
        let mut presentation = None;
        if track.active != Some(cfg) {
            let mut header = config.clone();
            if let Encoded::AudioConfig {
                config,
                audio_format,
                ..
            } = &mut header
            {
                let edit = if track.last_dts.is_none() {
                    clip_edit(record, audio_format.sample_rate.as_hz())?
                } else {
                    None
                };
                match config.as_mut() {
                    AudioConfig::AAC(_) => presentation = edit,
                    AudioConfig::Opus(opus) => {
                        opus.pre_skip = edit.map_or(0, |e| e.skip_samples as u16);
                    }
                    AudioConfig::Mp3(_) | AudioConfig::Ac3(_) => {
                        return Err(AnalyzerError::InvalidRange(
                            "unsupported audio configuration for MP4 export".into(),
                        ));
                    }
                }
            }
            mux.write_frame(&header)?;
            track.active = Some(cfg);
        }
        mux.write_sample(
            config,
            RemuxSample {
                payload: session.source.slice_bytes(frame.payload_range.clone())?,
                dts_ns: record.dts_ns,
                pts_ns: record.pts_ns,
                clock,
                is_sync: frame.kind == FrameKind::VideoKey,
                presentation,
            },
        )?;
        track.last_dts = Some(record.dts_ns);
    }
    let stats = mux.finish()?;
    usize::try_from(stats.bytes_written)
        .map_err(|_| AnalyzerError::InvalidRange("MP4 output size exceeds platform limits".into()))
}
