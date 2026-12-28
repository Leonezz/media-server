//! A Layer III access unit borrows bytes from earlier physical frames. The
//! reservoir and the synthesis filter bank have distinct seek requirements.
mod history;

use std::{ops::Range, sync::Arc};

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{codecs::MP3_ID, effective_audio_config, units};
use analyzer_playback::{
    AudioChannels, AudioDecoder, AudioOrigin, AudioProbe, AudioPurpose, AudioRegion, AudioSeries,
    AudioSynthesis, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk, FrameError,
    Speaker,
};
use codec_common::audio::AudioConfig;
use codec_mp3::{
    BlockType, ChannelMode, Mp3Config, Mp3Frame, Window,
    decode::{BandEvidence, ChannelEvidence, DecodedFrame, Decoder, GranuleWindow, SourceSegment},
};
use wire_codec::{InspectFocus, WireDecode, WireInspect};

use crate::{
    audio::{self, Access, Position, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct Mp3Decoder {
    active: Option<(Position, Mp3Config, Stream)>,
}

#[derive(Default)]
struct Stream {
    decoder: Box<Decoder>,
    history: history::History,
}

fn read(access: &Access<'_>) -> Result<Mp3Frame, AudioIssue> {
    let frame = Mp3Frame::decode_exact(access.bytes()?)?;
    frame.validate_crc()?;
    if let Some(config) = effective_audio_config(access.session, access.frame.id)
        && !matches!(config, AudioConfig::Mp3(expected) if *expected == frame.config())
    {
        return Err(AudioIssue::Configuration);
    }
    Ok(frame)
}

fn start(
    access: &Access<'_>,
    target: &Mp3Frame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Stream, AudioIssue> {
    let mut stream = Stream::default();
    // Two granules cover hybrid overlap and all synthesis delay lines. The
    // earliest granule can itself borrow data. Extend the scan by the actual
    // byte deficit, including VBR frames with only a few usable bytes.
    let warm = history::warmup(target.config());
    let mut needed = usize::from(target.side_info.main_data_begin);
    let mut history = Vec::new();
    while history.len() < warm || needed > 0 {
        check(cancelled)?;
        let Some(prior) = access.prior(history.len() + 1)? else {
            break;
        };
        let frame = read(&prior).map_err(|e| e.preroll(prior.frame, "mp3.preroll"))?;
        if frame.config() != target.config() {
            break;
        }
        needed = needed.saturating_sub(frame.main_data_and_ancillary.len());
        if history.len() < warm {
            needed = needed.max(usize::from(frame.side_info.main_data_begin));
        }
        history.push((prior.frame, frame));
    }
    for (i, (record, frame)) in history.iter().enumerate().rev() {
        check(cancelled)?;
        let failed = |e| AudioIssue::from(e).preroll(record, "mp3.preroll");
        if i >= warm {
            stream.decoder.prime(frame).map_err(failed)?;
        } else {
            let output = stream.decoder.decode(frame).map_err(failed)?;
            stream
                .history
                .remember(record.id, frame.config(), output.channels, output.sources);
        }
    }
    Ok(stream)
}

fn speakers(mode: ChannelMode) -> ChannelLayout {
    match mode {
        ChannelMode::Mono => ChannelLayout::mono(),
        ChannelMode::DualChannel => {
            ChannelLayout::new([Speaker::DualMonoLeft, Speaker::DualMonoRight])
        }
        ChannelMode::Stereo | ChannelMode::JointStereo => ChannelLayout::stereo(),
    }
}

fn origins(
    access: &Access<'_>,
    segments: &[SourceSegment],
    bits: Range<usize>,
) -> Result<Vec<AudioOrigin>, AudioIssue> {
    let mut fragments = Vec::new();
    for segment in segments {
        let base = segment.main_data_bytes.start * 8;
        let lo = base.max(bits.start);
        let hi = (segment.main_data_bytes.end * 8).min(bits.end);
        if lo >= hi {
            continue;
        }
        let source = access
            .prior(segment.frames_back)?
            .ok_or(AudioIssue::InvalidUnit)?;
        let offset = segment.frame_bytes.start * 8;
        fragments.extend(source.origins(offset + (lo - base)..offset + (hi - base))?);
    }
    if fragments
        .iter()
        .map(|s| s.bits.end - s.bits.start)
        .sum::<u64>()
        != bits.len() as u64
    {
        return Err(AudioIssue::InvalidUnit);
    }
    Ok(fragments)
}

fn series(
    name: &str,
    unit: &'static str,
    bands: &[BandEvidence],
    value: fn(&BandEvidence) -> f32,
) -> AudioSeries {
    AudioSeries {
        label: name.into(),
        axis: "Band / window",
        first_index: 0,
        unit,
        values: bands.iter().map(value).collect(),
    }
}

fn probe(
    access: &Access<'_>,
    frame: &Mp3Frame,
    output: &DecodedFrame,
    layout: &ChannelLayout,
    history: &history::History,
    windows: &[GranuleWindow],
) -> Result<AudioProbe, AudioIssue> {
    let channel_origins =
        |ch: &ChannelEvidence| history::channel_origins(access, &output.sources, ch);
    let mut regions = Vec::with_capacity(output.channels.len());
    let mut end = 0;
    for ch in &output.channels {
        let g = &ch.info;
        let window = match g.window {
            Window::Long { .. } => "Long",
            Window::Switched {
                mixed_block_flag: true,
                ..
            } => "Mixed",
            Window::Switched { block_type, .. } => match block_type {
                BlockType::Start => "Start",
                BlockType::Short => "Short",
                BlockType::Stop => "Stop",
            },
        };
        let bands = &ch.bands;
        let start = usize::from(ch.granule) * GranuleWindow::SAMPLES;
        end = end.max(ch.main_data_bits.end);
        let mut plots = vec![
            series("Scalefactor", "index", bands, |b| f32::from(b.scalefactor)),
            series("Requantization gain", "×", bands, |b| b.gain),
            series("Spectral energy", "Σx²", bands, |b| b.energy),
            series("Scalefactor band", "band", bands, |b| f32::from(b.band)),
            series("First Huffman line", "line", bands, |b| {
                b.lines.start as f32
            }),
            series("Huffman lines", "lines", bands, |b| b.lines.len() as f32),
        ];
        if bands.iter().any(|b| b.window.is_some()) {
            plots.push(series("Short window (−1 = long)", "index", bands, |b| {
                b.window.map_or(-1., f32::from)
            }));
        }
        if frame.header.channel_mode == ChannelMode::JointStereo {
            plots.push(series("Mid/side stereo", "flag", bands, |b| {
                u8::from(b.mid_side).into()
            }));
            plots.push(series("Intensity stereo", "flag", bands, |b| {
                u8::from(b.intensity).into()
            }));
        }
        let (sources, reused) = channel_origins(ch)?;
        regions.push(AudioRegion {
            sample_codes: None,
            channels: AudioChannels::Output(usize::from(ch.channel)),
            label: format!(
                "Granule {} · {}",
                ch.granule,
                layout.label(usize::from(ch.channel))
            ),
            samples: start..start + GranuleWindow::SAMPLES,
            fields: vec![
                ("Window", window.into()),
                ("part2_3_length", format!("{} bits", g.part2_3_length)),
                ("Scalefactors", format!("{} bits", ch.part2_bits)),
                ("Reused scalefactors", format!("{reused} bits")),
                ("Huffman data", format!("{} bits", ch.huffman_bits)),
                ("Stuffing", format!("{} bits", ch.stuffing_bits)),
                ("global_gain", g.global_gain.to_string()),
                ("big_values", g.big_values.to_string()),
                ("Nonzero lines", ch.nonzero_lines.to_string()),
            ],
            sources,
            series: plots,
        });
    }
    // The two coded spectra may also contribute to both outputs. Keep the
    // original per-channel plots and reservoir fragments independently
    // addressable. Do not join physical ranges across a reservoir boundary.
    if layout.len() == 2 {
        for pair in output.channels.as_chunks::<2>().0 {
            let Some(reason) = history::sharing(pair) else {
                continue;
            };
            let start = usize::from(pair[0].granule) * GranuleWindow::SAMPLES;
            let mut sources = Vec::new();
            for ch in pair {
                let (origins, _) = channel_origins(ch)?;
                sources.extend(origins);
            }
            regions.push(AudioRegion {
                sample_codes: None,
                channels: AudioChannels::routed(
                    pair.iter().map(|ch| usize::from(ch.channel)),
                    reason,
                ),
                samples: start..start + GranuleWindow::SAMPLES,
                label: format!("Granule {} · {}", pair[0].granule, reason.label()),
                fields: vec![(
                    "Contribution",
                    "Both coded channels contribute to stereo reconstruction".into(),
                )],
                sources,
                series: Vec::new(),
            });
        }
    }
    Ok(AudioProbe {
        integer_pcm: None,
        truncated: false,
        windows: history.windows(access, output, windows, layout.len())?,
        synthesis: Some(AudioSynthesis {
            transform: "Hybrid IMDCT, overlap-add and polyphase synthesis",
            history: "The first 480 samples of a granule can use two prior granules, the last 96 use at most one. Each includes its own reservoir fragments.",
        }),
        title: "MPEG Audio Layer III",
        fields: vec![
            (
                "Bit rate",
                format!("{} kb/s", frame.header.bitrate_bps() / 1000),
            ),
            (
                "main_data_begin",
                format!("{} B", frame.side_info.main_data_begin),
            ),
            ("Main data", format!("{end} bits")),
            (
                "Physical data area",
                format!("{} B", frame.main_data_and_ancillary.len()),
            ),
            (
                "CRC",
                if frame.crc.is_some() {
                    "Valid"
                } else {
                    "Absent"
                }
                .into(),
            ),
        ],
        sources: origins(access, &output.sources, 0..end)?,
        regions,
    })
}

impl AudioDecoder for Mp3Decoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let previous = self.active.take();
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let run = || -> Result<_, AudioIssue> {
            check(cancelled)?;
            let access = Access::new(session, record, MP3_ID)?;
            let frame = read(&access)?;
            let mut stream = match previous {
                Some((pos, cfg, stream)) if cfg == frame.config() && access.follows(pos) => stream,
                _ => start(&access, &frame, cancelled)?,
            };
            check(cancelled)?;
            let layout = speakers(frame.header.channel_mode);
            let (output, probe) = if purpose == AudioPurpose::Analysis {
                let (output, windows) = stream.decoder.decode_measured(&frame)?;
                check(cancelled)?;
                let detail = probe(&access, &frame, &output, &layout, &stream.history, &windows)?;
                (output, Some(Arc::new(detail)))
            } else {
                (stream.decoder.decode(&frame)?, None)
            };
            check(cancelled)?;
            stream
                .history
                .remember(id, frame.config(), output.channels, output.sources);
            self.active = Some((access.position, frame.config(), stream));
            Ok(DecodedAudioChunk {
                gaps: Vec::new(),
                layout,
                sample_rate: frame.config().sample_rate(),
                samples: output.pcm,
                probe,
            })
        };
        run().map_err(|issue| issue.at(record, "mp3.decode"))
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        MP3_ID,
        audio::MAX_PACKET_BYTES,
        focus,
        cancelled,
        |access, bytes, stop| {
            if unit.kind != units::MP3_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            let report = Mp3Frame::inspect_bytes(bytes);
            let frame = report.parsed?;
            let mut tree = report.tree;
            let mut stream = start(access, &frame, stop)?;
            check(stop)?;
            let output = stream.decoder.decode_inspected(&frame)?;
            let parent = tree
                .find_by_path("main_data.main_data_and_ancillary")
                .ok_or(AudioIssue::InvalidUnit)?
                .id;
            let child = output.tree.ok_or(AudioIssue::InvalidUnit)?;
            tree.attach_decoded(parent, "Layer III main data", output.main_data, child);
            Ok((tree, None))
        },
    )
}
