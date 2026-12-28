use std::{ops::Range, sync::atomic::AtomicBool};

use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, TrackKind,
    export::{ExistingFile, write_export},
};
use analyzer_playback::{
    AudioAnalysis, AudioChannels, AudioContext, AudioCursor, AudioDecoder, AudioOrigin,
    AudioProgram, AudioRegion, AudioSampleCode, AudioSampleKind, AudioTerm, AudioWindowKind,
    DecodedAudioChunk, frame::measured_ranges,
};
use analyzer_runtime::context::{analyze_audio_context, bin_samples, decode_audio_interval};
use serde_json::{Value, json};

use super::{Operation, Request, validate_interval};
use crate::{
    InputArgs, ProbeError,
    output::Report,
    selection::{self, Clock},
};

pub(crate) fn program(id: Option<u8>, with_dependents: bool) -> Option<AudioProgram> {
    id.map(|id| {
        if with_dependents {
            AudioProgram::Complete(id)
        } else {
            AudioProgram::Independent(id)
        }
    })
}

fn cursor(requested: Option<AudioProgram>) -> AudioCursor {
    let mut decoder = analyzer_decode::playback().audio();
    decoder.select_program(requested);
    decoder
}

/// Describe the same selection for PCM-only windows and single-frame jobs.
pub(crate) fn describe_pcm(
    data: &mut Value,
    key: &str,
    frame: &MediaFrame,
    requested: Option<AudioProgram>,
) {
    let default = || {
        frame
            .codec
            .id()
            .and_then(|codec| analyzer_decode::playback().audio_provider(codec))
            .and_then(|provider| provider.default_program())
    };
    if let Some(selection) = requested.or_else(default) {
        data[key] = match selection {
            AudioProgram::Independent(id) => {
                json!({"independent_substream":id,"other_substreams":"excluded"})
            }
            AudioProgram::Complete(id) => {
                json!({"independent_substream":id,"other_substreams":"associated_dependents"})
            }
        };
    }
}

pub(super) fn run(
    q: &Request,
    s: &AnalysisSession,
    input: &InputArgs,
) -> Result<Report, ProbeError> {
    let command = match q.operation {
        Operation::Frame => "audio.frame",
        Operation::Sample => "audio.sample",
        Operation::Waveform => "audio.waveform",
        Operation::Spectrum => "audio.spectrum",
        Operation::Spectrogram => "audio.spectrogram",
        Operation::Wav => return wav(s, q, input),
    };
    let frame = if let Some(id) = q.record {
        selection::record(s, id, q.track)?
    } else {
        let track = selection::media_track(s, q.track, TrackKind::Audio)?;
        selection::at_time(
            s,
            Some(track.0),
            q.time.ok_or(ProbeError::Usage("select an audio record"))?,
            q.clock.unwrap_or_default(),
        )?
    };
    if frame.kind != FrameKind::Audio {
        return Err(ProbeError::Unavailable("expected an audio access unit"));
    }
    let mut report = Report::new(
        command,
        Some(s),
        json!({
            "record":frame.id,"track":frame.track_id,"pts_us":Clock::Pts.read(s,frame),
        }),
        json!({}),
    );
    let selected = program(q.program, q.with_dependents);
    if q.window.is_some() || matches!(q.operation, Operation::Waveform | Operation::Spectrogram) {
        window(s, q, frame, selected, &mut report)?;
    } else {
        let pcm = cursor(selected).decode_audio(s, frame.id)?;
        let analysis = pcm.analysis();
        measure(q, &analysis, &mut report)?;
    }
    describe_pcm(&mut report.data, "pcm_scope", frame, selected);
    Ok(report)
}

fn sources(origins: &[AudioOrigin]) -> Vec<Value> {
    origins
        .iter()
        .map(|o| json!({"record":o.frame_id, "media_bits":o.bits}))
        .collect()
}

fn contribution(term: &AudioTerm<f64>) -> Value {
    json!({"value":term.value, "sources":sources(&term.sources)})
}

fn sample_code(code: &AudioSampleCode) -> Value {
    let kind = match code.kind {
        AudioSampleKind::Constant => "constant",
        AudioSampleKind::Verbatim => "verbatim",
        AudioSampleKind::WarmUp => "warm_up",
        AudioSampleKind::RiceResidual => "rice_residual",
        AudioSampleKind::RawResidual => "raw_residual",
        AudioSampleKind::GolombResidual => "golomb_residual",
        AudioSampleKind::LowBits => "low_bits",
        AudioSampleKind::ImplicitZero => "implicit_zero",
    };
    json!({"kind":kind, "samples":code.samples, "sources":sources(&code.sources)})
}

fn region(
    index: usize,
    region: &AudioRegion,
    series: bool,
    code: Option<&AudioSampleCode>,
) -> Value {
    let channels = match &region.channels {
        AudioChannels::Output(i) => json!({"kind":"output","outputs":[i]}),
        AudioChannels::Shared(group) => {
            json!({"kind":"shared","outputs":group.outputs(),"reason":group.reason.label()})
        }
        AudioChannels::Global => json!({"kind":"global"}),
        AudioChannels::Unmapped => json!({"kind":"unmapped"}),
        AudioChannels::Unknown => json!({"kind":"unknown"}),
    };
    let measurements = region
        .series
        .iter()
        .map(|s| {
            let mut row = json!({"label":s.label,"axis":s.axis,"first_index":s.first_index,
            "unit":s.unit,"count":s.values.len()});
            if series {
                row["values"] = json!(s.values);
            }
            row
        })
        .collect::<Vec<_>>();
    let mut result = json!({"index":index,"channels":channels,"label":region.label,"samples":region.samples,"fields":region.fields,
        "sources":sources(&region.sources),"series":measurements});
    if let Some(code) = code {
        result["sample_code"] = sample_code(code);
    }
    result
}

fn measure(q: &Request, a: &AudioAnalysis, report: &mut Report) -> Result<(), ProbeError> {
    let channel = q.channel.unwrap_or(0);
    let plane = a
        .channels
        .get(channel)
        .ok_or(ProbeError::Usage("channel index out of range"))?;
    let filter = (q.operation != Operation::Frame || q.channel.is_some()).then_some(channel);
    report.selection["channel"] = json!(filter);
    if !a.gaps.is_empty() {
        report.partial(json!({"code":"missing_samples","gaps":a.gaps}));
    }
    if q.operation == Operation::Spectrum {
        let spectrum = &plane.spectrum;
        if spectrum.magnitudes.is_empty() {
            return Err(ProbeError::Unavailable("no continuous run for a spectrum"));
        }
        report.data = q.page.collect(spectrum.magnitudes.iter().enumerate().map(|(bin,&amplitude)|
            json!({"bin":bin,"frequency_hz":bin as f64*f64::from(spectrum.bin_hz),"amplitude":amplitude})));
        report.data["spectrum"] = json!({"unit":"linear","samples":a.spectrum_samples,
            "peak_hz":spectrum.peak_hz,"bin_hz":spectrum.bin_hz,"bins":spectrum.magnitudes.len()});
    } else {
        if let Some(index) = q.sample {
            if index >= a.samples_per_channel {
                return Err(ProbeError::Usage("sample index out of range"));
            }
            report.selection["sample"] = index.into();
            report.data["value"] = json!(a.sample(channel, index));
            if let Some(pcm) = a.integer_sample(channel, index) {
                report.data["integer_pcm"] = json!({
                    "value": pcm.value,
                    "bits_per_sample": pcm.bits_per_sample,
                    "native_index": pcm.native_index,
                });
            }
        }
        if let Some(probe) = &a.probe {
            let page = a.region_page(filter, q.sample, q.page.cursor, q.page.limit as usize);
            if page.partial {
                report.partial(json!({"code":"partial_audio_attribution",
                    "truncated":probe.truncated, "synthesized":page.synthesis.is_some()}));
            }
            report.data["rows"] = Value::Array(
                page.indices
                    .into_iter()
                    .map(|index| {
                        region(
                            index,
                            &probe.regions[index],
                            q.series,
                            page.sample_codes.get(&index),
                        )
                    })
                    .collect(),
            );
            report.data["next_cursor"] = json!(page.next_cursor);
            let synthesis = if q.sample.is_some() {
                page.synthesis
            } else {
                probe.synthesis
            };
            report.data["probe"] = json!({"title":probe.title,"fields":probe.fields,
                "sources":sources(&probe.sources),"region_count":probe.regions.len(),
                "truncated":probe.truncated,
                "synthesis":synthesis.map(|s| json!({"transform":s.transform,"history":s.history}))});
            if let Some(window) = page.window {
                let kind = match window.kind {
                    AudioWindowKind::OverlapAdd => "overlap_add",
                    AudioWindowKind::TimeScaling => "time_scaling",
                };
                report.data["probe"]["synthesis"]["overlap"] = json!({
                    "kind":kind, "channel":window.channel, "first_sample":window.first_sample,
                    "current":contribution(&window.current),
                    "previous":window.previous.as_ref().map(contribution),
                });
            }
        } else {
            report.partial(json!({"code":"not_captured","operation":"audio_regions"}));
        }
    }
    report.data["sample_rate"] = a.sample_rate.into();
    report.data["samples_per_channel"] = a.samples_per_channel.into();
    report.data["channels"] = json!(
        a.channels
            .iter()
            .enumerate()
            .filter(|(i, _)| filter.is_none_or(|ch| ch == *i))
            .map(|(i, c)| json!({"channel":i,"speaker":a.layout.label(i),
            "peak":c.peak,"rms":c.rms,"peak_hz":c.spectrum.peak_hz}))
            .collect::<Vec<_>>()
    );
    Ok(())
}

fn window(
    s: &AnalysisSession,
    q: &Request,
    frame: &MediaFrame,
    selected: Option<AudioProgram>,
    report: &mut Report,
) -> Result<(), ProbeError> {
    let seconds = q.window.unwrap_or(5);
    let ctx = analyze_audio_context(
        cursor(selected),
        s,
        frame.id,
        seconds,
        &AtomicBool::new(false),
    )?;
    let channel = q.channel.unwrap_or(0);
    let plot = ctx
        .channels
        .get(channel)
        .ok_or(ProbeError::Usage("channel index out of range"))?;
    report.selection["channel"] = channel.into();
    report.selection["window_seconds"] = seconds.into();
    let count = ctx.samples();
    report.data = match q.operation {
        Operation::Waveform => q
            .page
            .collect(plot.waveform.iter().enumerate().map(|(bin, extrema)| {
            let samples = bin_samples(bin, plot.waveform.len(), count);
            json!({"bin":bin,"samples":samples,"min":extrema.map(|v|v.0),"max":extrema.map(|v|v.1)})
        })),
        Operation::Spectrogram => q.page.collect(
            plot.spectrogram
                .chunks_exact(ctx.bins)
                .enumerate()
                .map(|(column, values)| {
                    let samples = bin_samples(column, ctx.columns, count);
                    let measured = measured_ranges(&ctx.pcm.gaps, samples.clone())
                        .next()
                        .is_some();
                    json!({"column":column,"samples":samples,"levels":measured.then_some(values)})
                }),
        ),
        Operation::Spectrum => spectrum_column(q, frame.id, &ctx, channel)?,
        _ => unreachable!("validated window operation"),
    };
    if q.operation == Operation::Waveform {
        report.data["bins"] = plot.waveform.len().into();
    } else {
        report.data["spectrum"] = json!({"columns":ctx.columns,"bins":ctx.bins,"bin_hz":ctx.frequency_hz(1),
            "level_min_dbfs":-96,"level_max_dbfs":0,"max_level":255});
    }
    report.data["window"] = json!({"start_us":ctx.start_us,"sample_rate":ctx.pcm.sample_rate,
        "speaker":ctx.pcm.layout.label(channel),"samples_per_channel":count,
        "selected_samples":ctx.span(frame.id),"skipped_records":ctx.skipped,"gaps":ctx.pcm.gaps});
    if !ctx.pcm.gaps.is_empty() || ctx.skipped != 0 || ctx.span(frame.id).is_none() {
        report.partial(json!({"code":"missing_samples"}));
    }
    Ok(())
}

fn spectrum_column(
    q: &Request,
    id: FrameId,
    ctx: &AudioContext,
    channel: usize,
) -> Result<Value, ProbeError> {
    let sample =
        ctx.frame_spans(id)
            .first()
            .map(|s| s.samples.start)
            .ok_or(ProbeError::Unavailable(
                "no measured audio in the selected record",
            ))?;
    let levels = ctx
        .spectrum_at(sample, channel)
        .ok_or(ProbeError::Unavailable(
            "no spectrum for the selected record",
        ))?;
    let mut data =
        q.page.collect(levels.iter().enumerate().map(
            |(bin, level)| json!({"bin":bin,"frequency_hz":ctx.frequency_hz(bin),"level":level}),
        ));
    data["context_sample"] = sample.into();
    Ok(data)
}

// Within a strictly increasing run, the last packet at or before the
// requested start owns the boundary. After a PTS reset, more than one run
// can own it. Never silently splice runs or choose the last one by file order.
fn interval_start(
    s: &AnalysisSession,
    track: Option<u32>,
    record: Option<u32>,
    start: i64,
) -> Result<&MediaFrame, ProbeError> {
    let track = if let Some(id) = record {
        let frame = selection::record(s, id, track)?;
        if frame.kind != FrameKind::Audio {
            return Err(ProbeError::Usage("expected an audio start record"));
        }
        frame.track_id
    } else {
        selection::media_track(s, track, TrackKind::Audio)?
    };
    let mut frames = s
        .track_frames(track)
        .iter()
        .filter_map(|id| s.frame(*id))
        .filter(|f| f.kind == FrameKind::Audio)
        .filter_map(|f| Some((Clock::Pts.read(s, f)?, f)))
        .peekable();
    let mut selected = None;
    while let Some((pts, frame)) = frames.next() {
        if pts > start || record.is_some_and(|n| n != frame.id.0) {
            continue;
        }
        if frames
            .peek()
            .is_some_and(|(next, _)| *next > pts && *next <= start)
        {
            continue;
        }
        // A stale packet at the end of a previous run cannot cover times
        // outside its sample duration. The decoder still verifies every
        // sample, including gaps and rounding at either boundary.
        if pts < start
            && s.audio_duration_us(frame.id)
                .is_some_and(|us| pts.abs_diff(start) >= us)
        {
            continue;
        }
        if selected.replace(frame).is_some() {
            return Err(ProbeError::Usage(
                "multiple audio records cover --from, select a start record",
            ));
        }
    }
    selected.ok_or(if record.is_some() {
        ProbeError::Usage("the selected audio record does not cover --from")
    } else {
        ProbeError::Unavailable("no audio covering the requested PTS start")
    })
}

pub(crate) fn interval(
    s: &AnalysisSession,
    track: Option<u32>,
    record: Option<u32>,
    selected: Option<AudioProgram>,
    bounds: Range<i64>,
) -> Result<(&MediaFrame, DecodedAudioChunk), ProbeError> {
    let frame = interval_start(s, track, record, bounds.start)?;
    let pcm = decode_audio_interval(
        cursor(selected),
        s,
        frame.id,
        bounds,
        &AtomicBool::new(false),
    )?;
    Ok((frame, pcm))
}

fn wav(s: &AnalysisSession, q: &Request, input: &InputArgs) -> Result<Report, ProbeError> {
    let path = q
        .output
        .as_ref()
        .ok_or(ProbeError::Usage("wav requires --output"))?;
    let bounds = validate_interval(q.from, q.to)?;
    let selected = program(q.program, q.with_dependents);
    let (frame, pcm) = interval(s, q.track, q.record, selected, bounds.clone())?;
    let count = pcm.samples.len() / pcm.layout.len();
    let bytes = analyzer_runtime::wave_bytes(&pcm, 0..count)?;
    write_export(path, &bytes, &input.paths(), ExistingFile::Reject)?;
    let mut report = Report::new(
        "audio.wav",
        Some(s),
        json!({"track":frame.track_id,"record":frame.id,"from_us":bounds.start,"to_us":bounds.end}),
        json!({"sample_rate":pcm.sample_rate,"samples_per_channel":count,"channels":pcm.layout.len(),
            "format":"f32le","wav_bytes":bytes.len()}),
    );
    describe_pcm(&mut report.data, "pcm_scope", frame, selected);
    Ok(report)
}
