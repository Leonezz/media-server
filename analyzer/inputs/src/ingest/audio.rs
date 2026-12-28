//! Single-track elementary audio. The reader owns byte boundaries, metadata
//! and the exact clock. Framing and interpretation come from the codec.
use std::ops::Range;

use id3_formats::{Id3v1Tag, Id3v2Header, Id3v2Tag};
use wire_codec::{WireDecode, WireFrame};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::IngestDraft;
use crate::{
    AnalyzerError, AnalyzerResult, ByteSource, ClockDomain, CodecKind, FrameId, FrameKind,
    FrameTime, IndexObserver, IndexPhase, InputFormat, InspectTarget, MediaFrame, MediaTrack,
    PacketId, PacketRecord, SubUnit, SubUnitId, TrackId, TrackKind,
    audio::{FrameInfo, Syntax, binding},
};

/// Only format changes need an entry. Bitrate changes in a VBR file do
/// not reset synthesis state. Damaged frames terminate the previous run.
#[derive(Clone, Debug, Default)]
pub(crate) struct Runs(imbl::OrdMap<FrameId, Boundary>);

#[derive(Debug, Clone)]
enum Boundary {
    Active(Run),
    Damaged(Option<(u32, u32)>),
}

#[derive(Clone, Debug)]
pub(crate) struct Run {
    pub info: FrameInfo,
    pub epoch: u64,
}

impl Runs {
    pub fn at(&self, id: FrameId) -> Option<&Run> {
        match self.0.get_prev(&id)?.1 {
            Boundary::Active(run) => Some(run),
            Boundary::Damaged(_) => None,
        }
    }

    pub fn clock(&self, id: FrameId) -> Option<(u32, u32)> {
        match self.0.get_prev(&id)?.1 {
            Boundary::Active(run) => Some((run.info.rate, run.info.samples)),
            Boundary::Damaged(clock) => *clock,
        }
    }

    fn record(&mut self, id: FrameId, info: Option<FrameInfo>, clock: Option<(u32, u32)>) {
        let Some(info) = info else {
            self.0.insert(id, Boundary::Damaged(clock));
            return;
        };
        let mut epoch = u64::from(id.0);
        if let Some(prev) = self.at(id) {
            if prev.info.samples == info.samples
                && prev.info.config.same_stream_config(&info.config)
            {
                return;
            }
            if prev.info.config.same_decoder_config(&info.config) {
                epoch = prev.epoch;
            }
        }
        self.0.insert(id, Boundary::Active(Run { info, epoch }));
    }
}

pub(super) struct Elementary {
    pub draft: IngestDraft,
    syntax: &'static Syntax,
    format: InputFormat,
    ticks: u64,
}

pub(super) struct ElementaryFrame {
    pub range: Range<usize>,
    pub payload_start: usize,
    /// Native rate and samples per channel. A short header has no duration.
    pub clock: Option<(u32, u32)>,
    pub damaged: bool,
    pub summary: String,
}

impl Elementary {
    pub fn new(
        codec: CodecKind,
        syntax: &'static Syntax,
        format: InputFormat,
        label: String,
        sample_rate: Option<u32>,
        channels: Option<u16>,
    ) -> Self {
        let draft = IngestDraft {
            tracks: vec![MediaTrack {
                id: TrackId(0),
                kind: TrackKind::Audio,
                codec,
                label,
                timescale: sample_rate.unwrap_or(1_000_000),
                decoder_config: None,
                width: None,
                height: None,
                sample_rate,
                channels,
                source_track_id: None,
                init_packet: None,
                container_info: None,
            }],
            ..Default::default()
        };
        Self {
            draft,
            syntax,
            format,
            ticks: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.draft.frames.len()
    }

    fn time(&self) -> FrameTime {
        let timescale = self.draft.tracks[0].timescale;
        FrameTime {
            domain: ClockDomain::MediaPts { timescale },
            ticks: self.ticks,
            elapsed_ticks: self.ticks.into(),
            numerator: 1,
            denominator: timescale,
        }
    }

    fn metadata(
        &mut self,
        range: Range<usize>,
        target: InspectTarget,
        label: &'static str,
    ) -> AnalyzerResult<()> {
        let id = record_id(self.draft.packets.len())?;
        self.draft.packets.push(PacketRecord {
            id: PacketId(id),
            index: id as usize,
            arrival_us: self.time().micros(),
            protocol: label.into(),
            seq: None,
            byte_range: range,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: target,
            summary: label.into(),
        });
        Ok(())
    }

    pub fn push(&mut self, frame: ElementaryFrame) -> AnalyzerResult<()> {
        let ElementaryFrame {
            range,
            payload_start,
            clock,
            summary,
            damaged,
        } = frame;
        let index = self.len();
        let id = FrameId(record_id(index)?);
        let packet = PacketId(record_id(self.draft.packets.len())?);
        let unit = SubUnitId(record_id(self.draft.sub_units.len())?);
        let mut scale = self.draft.tracks[0].timescale;
        if let Some((rate, _)) = clock
            && !scale.is_multiple_of(rate)
        {
            // All supported sample rates divide this clock. Convert the prefix
            // only on the first rate change, before exposing the recording.
            const COMMON: u32 = 28_224_000;
            if !COMMON.is_multiple_of(rate) || (self.ticks > 0 && !COMMON.is_multiple_of(scale)) {
                return Err(AnalyzerError::InvalidRange(
                    "Incompatible audio clock".into(),
                ));
            }
            let factor = u64::from(COMMON / scale);
            self.ticks = self.ticks.checked_mul(factor).ok_or_else(clock_overflow)?;
            scale = COMMON;
            self.draft.tracks[0].timescale = scale;
            for (_, time) in self.draft.frame_times.iter_mut() {
                time.domain = ClockDomain::MediaPts { timescale: scale };
                time.denominator = scale;
                time.ticks *= factor;
                time.elapsed_ticks *= i128::from(factor);
            }
        }
        let length = clock.map(|(rate, count)| u64::from(count) * u64::from(scale / rate));
        let time = self.time();
        let pts = time.micros() / 1000;
        self.ticks = self
            .ticks
            .checked_add(length.unwrap_or(0))
            .ok_or_else(clock_overflow)?;
        self.draft.sub_units.push(SubUnit {
            id: unit,
            frame_id: id,
            kind: self.syntax.kind,
            label: summary.clone(),
            byte_range: range.clone(),
            inspect_target: self.syntax.target,
        });
        self.draft.packets.push(PacketRecord {
            id: packet,
            index: packet.0 as usize,
            arrival_us: time.micros(),
            protocol: self.format.profile.badge.into(),
            seq: Some(id.0),
            byte_range: range.clone(),
            frame_id: Some(id),
            extra_frame_ids: Vec::new(),
            inspect_target: self.syntax.target,
            summary: summary.clone(),
        });
        self.draft.frames.push(MediaFrame {
            id,
            track_id: TrackId(0),
            index,
            kind: FrameKind::Audio,
            codec: self.draft.tracks[0].codec.clone(),
            dts_ms: pts,
            pts_ms: pts,
            cts_ms: 0,
            duration_ms: length.map(|count| (count * 1000 / u64::from(scale)) as i64),
            payload_range: payload_start..range.end,
            byte_range: range,
            gop_index: 0,
            sub_units: vec![unit],
            packet_ids: vec![packet],
            is_corrupted: damaged,
            is_error_propagated: false,
            summary,
        });
        self.draft.frame_times.insert(id, time);
        Ok(())
    }
}

fn clock_overflow() -> AnalyzerError {
    AnalyzerError::InvalidRange("Audio clock overflow".into())
}

fn record_id(index: usize) -> AnalyzerResult<u32> {
    u32::try_from(index).map_err(|_| AnalyzerError::InvalidRange("Too many audio records".into()))
}

// Bound metadata-only input before allocating one packet per tag.
const MAX_LEADING_TAGS: usize = 128;

pub(super) fn recognize(mut audio: &[u8], codec: &CodecKind, tagged: bool) -> bool {
    let Some(framing) = binding(codec).and_then(|b| b.framing) else {
        return false;
    };
    if tagged {
        for _ in 0..MAX_LEADING_TAGS {
            if !audio.starts_with(b"ID3") {
                break;
            }
            let Ok(Some(len)) = Id3v2Tag::peek_frame_len(audio) else {
                return false;
            };
            let Some(rest) = audio.get(len..) else {
                return false;
            };
            audio = rest;
        }
    }
    // The extension still selects the reader for short or malformed data.
    matches!((framing.length)(audio), Ok(Some(len)) if len > 0 && len <= audio.len())
}

pub(super) fn read(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
    format: InputFormat,
    codec: CodecKind,
    tagged: bool,
) -> AnalyzerResult<IngestDraft> {
    let binding = binding(&codec).expect("registered elementary audio reader");
    let syntax = binding.sample.expect("elementary sample syntax");
    let framing = binding.framing.expect("elementary frame boundary");
    let bytes = source.as_slice();
    let mut start = 0;
    let end = bytes.len();
    let mut metadata = Vec::new();
    while tagged && bytes[start..].starts_with(b"ID3") {
        if metadata.len() >= MAX_LEADING_TAGS {
            return Err(AnalyzerError::InvalidRange(
                "Too many leading ID3 tags".into(),
            ));
        }
        observer.checkpoint(IndexPhase::Reading {
            offset: start,
            bytes: end,
        })?;
        let header = Id3v2Header::decode_prefix(&bytes[start..])
            .map(|(header, _)| header)
            .ctx(AnalyzerError::RecordingHeader, |e| {
                frame!("analyzer.id3_header", format = "ID3v2", offset = start)
                    .with_reason(e.diagnostic())
            })?;
        let limit = start + header.tag_len().min(end - start);
        Id3v2Tag::decode_exact(source.slice_bytes(start..limit)?).ctx(
            AnalyzerError::RecordingHeader,
            |e| {
                frame!("analyzer.id3_tag", format = "ID3v2", offset = start)
                    .with_reason(e.diagnostic())
            },
        )?;
        metadata.push(start..limit);
        start = limit;
    }
    if start == end {
        return Err(AnalyzerError::EmptyInput(format.short_label()));
    }
    let mut stream = Elementary::new(
        codec,
        syntax,
        format,
        format.short_label().into(),
        None,
        None,
    );
    for tag in metadata {
        stream.metadata(tag, crate::targets::ID3V2, "ID3v2")?;
    }
    let mut pos = start;
    while pos < end {
        observer.checkpoint(IndexPhase::Reading {
            offset: pos,
            bytes: end,
        })?;
        let remaining = &bytes[pos..end];
        // A footer is recognized only on a frame boundary, never by looking
        // inside the last 128 bytes of a perfectly valid audio frame.
        if tagged
            && remaining.len() == Id3v1Tag::LEN
            && remaining.starts_with(b"TAG")
            && Id3v1Tag::decode_exact(remaining).is_ok()
        {
            stream.metadata(pos..end, crate::targets::ID3V1, "ID3v1")?;
            break;
        }
        let len = match (framing.length)(remaining) {
            Ok(Some(n)) if n > 0 => n.min(remaining.len()),
            Err(error) if stream.len() == 0 => {
                return Err(error).ctx(AnalyzerError::RecordingHeader, |e| {
                    frame!(
                        "analyzer.audio_header",
                        format = format.short_label(),
                        offset = pos
                    )
                    .with_reason(e.diagnostic())
                });
            }
            _ => remaining.len(),
        };
        let index = stream.len();
        let range = pos..pos + len;
        let parsed = (framing.parse)(source.slice_bytes(range.clone())?);
        let clock = parsed.as_ref().ok().map(|f| (f.info.rate, f.info.samples));
        if index == 0
            && let Some((rate, _)) = clock
        {
            stream.draft.tracks[0].timescale = rate;
        }
        let result = parsed.and_then(crate::audio::ParsedFrame::verified);
        let damaged = result.is_err();
        let summary = match &result {
            Ok(info) => {
                let track = &mut stream.draft.tracks[0];
                if track.sample_rate.is_none() {
                    track.sample_rate = Some(info.rate);
                    track.channels = Some(info.channels.into());
                    track.label = format!(
                        "{} · {} Hz · {} ch",
                        format.short_label(),
                        info.rate,
                        info.channels
                    );
                }
                format!(
                    "{} #{index} · {} Hz · {} ch · {} bit/s",
                    syntax.label, info.rate, info.channels, info.bitrate
                )
            }
            Err(error) => format!(
                "{} #{index} · {} at byte {pos}",
                syntax.label,
                error.report()
            ),
        };
        stream.draft.container_configs.project = Some(|configs, id| {
            Some(super::RecordMetadata::epoch(
                configs.elementary.at(id)?.epoch,
            ))
        });
        stream.draft.container_configs.elementary.record(
            FrameId(record_id(index)?),
            result.ok(),
            clock,
        );
        stream.push(ElementaryFrame {
            range,
            payload_start: pos,
            clock,
            damaged,
            summary,
        })?;
        pos += len;
    }
    if stream.len() == 0 {
        return Err(AnalyzerError::EmptyInput(format.short_label()));
    }
    Ok(stream.draft)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntityAnchor, Inputs, formats, inspect_lineage_node};

    fn mpeg(header: [u8; 4], len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[..4].copy_from_slice(&header);
        bytes
    }

    #[test]
    fn elementary_switches_keep_exact_clocks_and_per_sample_properties() {
        let a = mpeg([0xff, 0xfb, 0xa4, 0x44], 480);
        let b = mpeg([0xff, 0xfb, 0x96, 0x04], 385);
        let c = mpeg([0xff, 0xfb, 0x90, 0xc0], 417);
        let data = [a.as_slice(), &b, &c, &c, &a].concat();
        let session = Inputs::from_bytes("audio", data.into(), None).unwrap();
        assert_eq!(session.format, formats::MP3);
        assert_eq!(session.tracks[0].timescale, 28_224_000);
        let mut ticks = 0u64;
        for (i, (rate, channels, kbps, epoch)) in [
            (48000, 2, 160, 0),
            (48000, 2, 128, 0),
            (44100, 1, 128, 2),
            (44100, 1, 128, 2),
            (48000, 2, 160, 4),
        ]
        .into_iter()
        .enumerate()
        {
            let frame = &session.frames[i];
            let properties = session.audio_properties(frame.id).unwrap();
            assert_eq!(
                (
                    properties.sample_rate,
                    properties.channels,
                    properties.bit_rate
                ),
                (Some(rate), Some(channels), Some(kbps * 1000))
            );
            assert_eq!(session.sample_binding(frame).discontinuity, Some(epoch));
            assert_eq!(session.audio_configuration(frame.id), Some(frame.id));
            let time = session.frame_time(frame.id).unwrap();
            assert_eq!((time.ticks, time.denominator), (ticks, 28_224_000));
            assert_eq!(time.micros(), (ticks * 1_000_000 / 28_224_000) as i64);
            ticks += 1152 * u64::from(28_224_000 / rate);
        }
    }

    #[test]
    fn damaged_frames_preserve_timing_without_establishing_decoder_history() {
        let sample = include_bytes!("../../../../codec/ac3/tests/surround.ac3");
        let mut damaged = sample.to_vec();
        damaged[160] ^= 1;
        let data = [damaged.as_slice(), sample, &damaged, sample, &sample[..20]].concat();
        let session = Inputs::from_bytes("sync", data.into(), None).unwrap();
        assert_eq!(session.format, formats::AC3);
        assert_eq!(session.frames.len(), 5);
        for (i, frame) in session.frames.iter().enumerate() {
            assert_eq!(frame.is_corrupted, i % 2 == 0);
            assert_eq!(
                session.frame_time(frame.id).unwrap().micros(),
                i as i64 * 32_000
            );
            assert_eq!(
                session.audio_duration_us(frame.id),
                (i < 4).then_some(32_000)
            );
            assert_eq!(
                session.sample_binding(frame).discontinuity,
                (i % 2 == 1).then_some(i as u64)
            );
            let stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
            let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
            assert_eq!(view.raw_bytes.len(), if i == 4 { 20 } else { sample.len() });
            assert_eq!(view.error_message.is_some(), i == 4);
            if i < 4 {
                let crc = view.tree.find_by_path("crc1_valid").unwrap();
                assert_eq!(crc.value, wire_codec::SyntaxValue::Bool(i % 2 == 1));
            }
        }
    }

    #[test]
    fn enhanced_groups_keep_the_clock_through_checksum_failures_and_stop_at_a_truncated_tail() {
        const FILE: &[u8] = include_bytes!("../../../decode/tests/audio.mp4");
        let movie = Inputs::from_bytes("audio.mp4", FILE.into(), None).unwrap();
        let packet = movie
            .frames
            .iter()
            .find(|f| f.track_id == movie.tracks[2].id && f.kind == FrameKind::Audio)
            .unwrap();
        let data = &FILE[packet.byte_range.clone()];
        let mut damaged = data.to_vec();
        *damaged.last_mut().unwrap() ^= 1;
        let bytes = [data, &damaged, data, &data[..12]].concat();
        let s = Inputs::from_bytes("misleading.ac3", bytes.into(), None).unwrap();
        assert_eq!(s.format, formats::EAC3);
        assert_eq!(s.frames.len(), 4);
        for (i, f) in s.frames.iter().enumerate() {
            assert_eq!(f.byte_range.start, i * data.len());
            assert_eq!(s.frame_time(f.id).unwrap().micros(), i as i64 * 32000);
            assert_eq!(s.audio_duration_us(f.id), (i < 3).then_some(32000));
            assert_eq!(f.is_corrupted, i % 2 == 1);
            assert_eq!(
                s.sample_binding(f).discontinuity,
                (i % 2 == 0).then_some(i as u64)
            );
            assert_eq!(s.audio_configuration(f.id), (i % 2 == 0).then_some(f.id));
            assert_eq!(
                matches!(crate::effective_audio_config(&s, f.id),
                    Some(codec_common::audio::AudioConfig::Eac3(cfg))
                        if cfg.primary().sample_rate() == 48_000 && cfg.primary().channels() == 1),
                i % 2 == 0,
            );
        }
        let raw = include_bytes!("../../../../codec/ac3/tests/surround.ac3");
        assert_eq!(
            crate::detect_format(raw, Some(std::path::Path::new("other.ec3"))),
            formats::AC3
        );
    }

    #[test]
    fn metadata_must_start_at_a_boundary_and_cannot_hide_other_mpeg_layers() {
        let tag = b"ID3\x04\0\0\0\0\0\0".as_slice();
        let mut frame = mpeg([0xff, 0xfb, 0x90, 0x00], 417);
        frame[289..292].copy_from_slice(b"TAG");
        let bytes = [tag, tag, &frame].concat();
        let session = Inputs::from_bytes("track", bytes.into(), None).unwrap();
        assert_eq!(session.packets.len(), 3);
        assert_eq!(session.frames[0].byte_range, 20..437);
        for i in 0..2 {
            let header = &session.packets[i];
            assert_eq!(header.inspect_target, crate::targets::ID3V2);
            assert_eq!(header.frame_id, None);
            assert_eq!(header.byte_range, 10 * i..10 * i + 10);
        }
        for bytes in [
            [tag, &[0xff, 0xfd, 0x90, 0], &frame[4..]].concat(),
            [b"ID3\x04\0\0\0\0\0\x80".as_slice(), &frame].concat(),
            [b"ID3\x04\0\x10\0\0\0\0".as_slice(), tag, &frame].concat(),
            [tag.repeat(MAX_LEADING_TAGS + 1), frame].concat(),
        ] {
            let source = ByteSource::from_bytes("track.mp3", bytes.into());
            assert!(Inputs::from_source(source, formats::MP3).is_err());
        }
    }
}
