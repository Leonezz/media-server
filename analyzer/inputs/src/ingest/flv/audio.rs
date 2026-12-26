//! FLV keeps one physical tag even when it carries several audio access units.
use std::ops::Range;

use codec_common::audio::AudioConfig;
use flv_adapter::FlvDemuxState;
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::{AudioTagHeader, SoundRate, SoundType},
    enhanced::ex_audio::ex_audio_header::{AudioPacketType, ExAudioTagHeader},
    flv_tag_body::FLVTagBody,
};
use media_core::MediaFrame as Encoded;
use tokio_util::bytes::Bytes;
use wire_codec::subslice_byte_range;
use yams_diagnostics::Diagnostic;

use super::ensure_track;
use crate::{
    ClockAdjustment, ClockDomain, ClockModifier, FrameTime, SampleOffset,
    audio::{FrameInfo, Framing, Syntax, binding, identify},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, PacketId, PacketRecord, SubUnit, SubUnitId,
        TrackId, TrackKind,
    },
};

#[derive(Debug, Default)]
pub(super) struct AudioIndex {
    pub(super) track: Option<usize>,
    multitrack: Option<usize>,
    demux: FlvDemuxState,
    decoder_config: Option<AudioConfig>,
}

pub(crate) struct AudioClassification {
    pub(crate) codec: CodecKind,
    pub(crate) kind: FrameKind,
    multitrack: bool,
    modifier_ns: Option<ClockModifier>,
    summary: String,
}

pub(crate) fn classify_audio_header(header: &AudioTagHeader) -> AudioClassification {
    match header {
        AudioTagHeader::Legacy(leg) => {
            let codec = identify(leg.sound_format.into());
            let (kind, summary) = if leg.is_aac_sequence_header() {
                (FrameKind::Config, "AAC Sequence Header (ASC)".to_owned())
            } else {
                (
                    FrameKind::Audio,
                    format!("{} Audio Frame", codec.short_name()),
                )
            };
            AudioClassification {
                codec,
                kind,
                multitrack: false,
                modifier_ns: None,
                summary,
            }
        }
        AudioTagHeader::Enhanced(ex) => {
            // Even OneTrack wrappers can interleave different track IDs.
            let multitrack = ex.track_type.is_some() || ex.tracks.len() != 1;
            let codec = if multitrack {
                CodecKind::Unknown("Enhanced multitrack audio".into())
            } else {
                identify(
                    ex.tracks
                        .values()
                        .next()
                        .expect("one audio track")
                        .codec
                        .into(),
                )
            };
            let kind = match ex.packet_type {
                // An in-band stream's start marker has no decoder configuration.
                AudioPacketType::SequenceStart
                    if !multitrack && binding(&codec).is_none_or(|b| b.framing.is_none()) =>
                {
                    FrameKind::Config
                }
                AudioPacketType::CodedFrames => FrameKind::Audio,
                _ => FrameKind::Signaling,
            };
            let summary = if multitrack {
                format!(
                    "Enhanced multitrack audio {:?} (not decoded)",
                    ex.packet_type
                )
            } else {
                format!("Enhanced {} {:?}", codec.short_name(), ex.packet_type)
            };
            AudioClassification {
                codec,
                kind,
                multitrack,
                modifier_ns: ex.packet_mod_ex.timestamp_nano.map(|value| ClockModifier {
                    field: ExAudioTagHeader::F.timestamp_nano,
                    value,
                }),
                summary,
            }
        }
    }
}

struct Sample {
    range: Range<usize>,
    timestamp_ns: u64,
    info: FrameInfo,
}

impl AudioIndex {
    /// The production adapter validates the entire aggregate, including declarations,
    /// legacy 8 kHz signalling, frame count, and cumulative sample timestamps. Stage its
    /// state until the codec's stricter checks (including optional Layer III CRC) pass.
    fn samples(
        &mut self,
        tag: FLVTag,
        bytes: &Bytes,
        start: usize,
        framing: Framing,
    ) -> Result<Vec<Sample>, &'static str> {
        let mut demux = self.demux.clone();
        // Index raw wire ticks independently of the playback time origin.
        let frames = demux
            .decode_at(
                tag.body_with_filter.body,
                u64::from(tag.tag_header.timestamp),
            )
            .map_err(|error| error.diagnostic_or("flv.audio").code())?;
        let mut samples = Vec::with_capacity(frames.len());
        for frame in frames {
            // The adapter may also emit a synthesized configuration. It owns no
            // bytes in the tag. The corresponding AU is the inspectable declaration.
            let Encoded::Audio {
                frame_info,
                payload,
            } = frame
            else {
                continue;
            };
            let local = subslice_byte_range(bytes, &payload).ok_or("flv.audio_range")?;
            let info = framing
                .read(payload)
                .map_err(|error| error.diagnostic_or("flv.audio").code())?;
            samples.push(Sample {
                range: start + local.start..start + local.end,
                timestamp_ns: frame_info.timestamp_nano,
                info,
            });
        }
        self.demux = demux;
        Ok(samples)
    }

    fn track_for(
        &mut self,
        draft: &mut IngestDraft,
        audio: &AudioClassification,
        start: usize,
        accepted: bool,
        first: Option<&Sample>,
    ) -> TrackId {
        let slot = if audio.multitrack {
            &mut self.multitrack
        } else {
            &mut self.track
        };
        if !audio.multitrack && accepted {
            let changed_codec = slot.is_some_and(|i| draft.tracks[i].codec != audio.codec);
            let changed_format = first.is_some_and(|first| {
                self.decoder_config
                    .as_ref()
                    .is_some_and(|prev| !prev.same_decoder_config(&first.info.config))
            });
            if changed_codec || changed_format {
                // Keep the old track's clock, layout and configuration history intact.
                *slot = None;
                let mut config = draft.container_configs.flv.current();
                config.audio_mapping = None;
                draft.container_configs.flv.record(start, config);
                self.decoder_config = None;
                // When a new in-band codec starts, its own announcement may
                // already have installed a channel declaration in the demuxer.
                if binding(&audio.codec).and_then(|b| b.framing).is_none() {
                    self.demux = FlvDemuxState::default();
                }
            }
            if let Some(first) = first {
                self.decoder_config = Some(first.info.config.clone());
            }
        }
        ensure_track(
            &mut draft.tracks,
            slot,
            TrackKind::Audio,
            audio.codec.clone(),
            &format!("Audio ({})", audio.codec.short_name()),
        )
    }

    pub(super) fn push(
        &mut self,
        tag: FLVTag,
        bytes: &Bytes,
        range: Range<usize>,
        draft: &mut IngestDraft,
        gop_index: u32,
    ) {
        let FLVTagBody::Audio { header, body } = &tag.body_with_filter.body else {
            unreachable!()
        };
        let mut audio = classify_audio_header(header);
        let filtered = tag.tag_header.filter_enabled;
        // Translate raw AU ticks once, preserving sub-ms offsets across zero.
        let base_ms = i64::from(tag.tag_header.signed_timestamp_ms());
        let clock_shift_ns = (base_ms - i64::from(tag.tag_header.timestamp)) * 1_000_000;
        let timestamp_ns = u64::from(tag.tag_header.timestamp) * 1_000_000
            + u64::from(audio.modifier_ns.map_or(0, |modifier| modifier.value));
        // The FLV grammar reads the remaining tag bytes after the (possibly
        // filtered or extended) audio header. Keep the real end even if empty.
        let payload = body.clone();
        let legacy = match header {
            AudioTagHeader::Legacy(legacy) => Some((legacy.sound_rate, legacy.sound_type)),
            _ => None,
        };
        let binding = binding(&audio.codec);
        let framing = binding.and_then(|b| b.framing);
        let mut corrupted = false;
        let mut samples = Vec::new();
        if filtered {
            audio.summary = format!("Filtered {}", audio.summary);
            if audio.kind == FrameKind::Config {
                audio.kind = FrameKind::Signaling;
            }
        } else if let Some(framing) = framing {
            match self.samples(tag, bytes, range.start, framing) {
                Ok(units) => samples = units,
                Err(code) => {
                    corrupted = true;
                    audio.summary = format!(
                        "{} · invalid tag at byte {} ({code})",
                        audio.summary, range.start
                    );
                }
            }
        }

        let track_id = self.track_for(
            draft,
            &audio,
            range.start,
            !filtered && !corrupted,
            samples.first(),
        );
        let AudioClassification {
            codec,
            kind,
            multitrack,
            modifier_ns,
            mut summary,
        } = audio;
        let track = &mut draft.tracks[track_id.0 as usize];
        let mut duration_ms = None;
        let mut syntax = None;
        if let Some(first) = samples.first() {
            track.sample_rate = Some(first.info.rate);
            track.channels = Some(first.info.channels.into());
            summary = format!(
                "{} · {} frames · {} Hz · {} ch",
                codec.short_name(),
                samples.len(),
                first.info.rate,
                first.info.channels
            );
        } else if !filtered && !multitrack && framing.is_none() {
            if let Some(provider) = binding
                && let Some(input) = &provider.flv
            {
                let mut config = draft.container_configs.flv.current();
                syntax = provider.flv_syntax(kind, config.audio_mapping);
                if kind == FrameKind::Config {
                    match (input.read_header)(payload.clone()) {
                        Ok(Some(header)) => {
                            config.audio_mapping = Some((provider.id(), header.packet_layout));
                            draft.container_configs.flv.record(range.start, config);
                            track.sample_rate = header.rate;
                            track.channels = header.channels;
                            track.decoder_config = Some(payload.clone());
                        }
                        Ok(None) => {
                            summary = format!("{} Sequence Header (empty)", codec.short_name());
                            syntax = None;
                        }
                        Err(error) => {
                            // An invalid declaration cannot change the last
                            // known packet grammar or hide later damage.
                            track.channels = None;
                            track.sample_rate = None;
                            track.decoder_config = None;
                            corrupted = true;
                            summary = format!(
                                "{} · {}",
                                codec.short_name(),
                                error.diagnostic_or("flv.audio_header").code()
                            );
                        }
                    }
                } else if kind == FrameKind::Audio
                    && let Some(layout) = provider.flv_layout(config.audio_mapping)
                    && let Some(read) = input.read_packet
                {
                    match read(&payload, layout) {
                        Ok(info) => {
                            track.sample_rate = Some(info.rate);
                            track.channels.get_or_insert(info.channels);
                            duration_ms = info.milliseconds();
                            summary = format!(
                                "{} · {} ch · {}",
                                codec.short_name(),
                                info.channels,
                                info.duration
                            );
                        }
                        Err(error) => {
                            corrupted = true;
                            summary = format!(
                                "{} · {}",
                                codec.short_name(),
                                error.diagnostic_or("flv.audio_packet").code()
                            );
                        }
                    }
                }
            } else if let Some((rate, channels)) = legacy {
                track.sample_rate.get_or_insert(match rate {
                    SoundRate::KHZ5D5 => 5500,
                    SoundRate::KHZ11 => 11025,
                    SoundRate::KHZ22 => 22050,
                    SoundRate::KHZ44 => 44100,
                });
                track.channels.get_or_insert(match channels {
                    SoundType::Mono => 1,
                    SoundType::Stereo => 2,
                });
            }
        }

        let packet_id = PacketId(draft.packets.len() as u32);
        let packet = PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: (timestamp_ns as i64 + clock_shift_ns) / 1000,
            protocol: "FLV-Audio".to_owned(),
            seq: Some(packet_id.0),
            byte_range: range.clone(),
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::FLV_TAG,
            summary,
        };
        let codec = if filtered {
            CodecKind::Unknown(format!("Filtered {}", codec.short_name()))
        } else {
            codec
        };
        let mut output = TagOutput {
            packet,
            track_id,
            codec,
            kind,
            gop_index,
            corrupted,
            base_ms,
            modifier_ns,
            clock_shift_ns,
        };
        if samples.is_empty() {
            output.append(
                draft,
                Record {
                    range: range.end - payload.len()..range.end,
                    timestamp_ns,
                    sample_offset: None,
                    duration_ms,
                    syntax,
                    summary: output.packet.summary.clone(),
                },
            );
        } else {
            let syntax = binding.and_then(|b| b.sample);
            let payload_start = range.end - payload.len();
            let mut elapsed_samples = 0;
            for unit in samples {
                let info = unit.info;
                // The adapter has validated all units in this tag against one
                // sample clock. Keep its actual timestamp delta and the exact
                // contributing prefix, without summing rounded durations.
                let sample_offset = (elapsed_samples != 0).then(|| SampleOffset {
                    media: payload_start..unit.range.start,
                    elapsed_samples,
                    sample_rate_hz: info.rate,
                    offset_ns: unit.timestamp_ns - timestamp_ns,
                });
                elapsed_samples += u64::from(info.samples);
                output.append(
                    draft,
                    Record {
                        range: unit.range,
                        timestamp_ns: unit.timestamp_ns,
                        sample_offset,
                        duration_ms: Some(i64::from(info.samples) * 1000 / i64::from(info.rate)),
                        syntax,
                        summary: format!(
                            "{} · {} Hz · {} ch · {} kb/s",
                            output.codec.short_name(),
                            info.rate,
                            info.channels,
                            info.bitrate / 1000
                        ),
                    },
                );
            }
        }
        draft.packets.push(output.packet);
    }
}

/// Every index projection is committed using the same physical tag and
/// track. Only the payload, presentation instant and syntax belong to the AU.
struct TagOutput {
    packet: PacketRecord,
    track_id: TrackId,
    codec: CodecKind,
    kind: FrameKind,
    gop_index: u32,
    corrupted: bool,
    base_ms: i64,
    modifier_ns: Option<ClockModifier>,
    clock_shift_ns: i64,
}

impl TagOutput {
    fn append(&mut self, draft: &mut IngestDraft, record: Record) {
        let packet = &mut self.packet;
        let id = FrameId(draft.frames.len() as u32);
        if packet.frame_id.is_none() {
            packet.frame_id = Some(id);
        } else {
            packet.extra_frame_ids.push(id);
        }
        // A plain tag timestamp has millisecond precision. Preserve that
        // resolution across tags while retaining all intra-tag sample offsets.
        let elapsed_ns = record.timestamp_ns as i64 + self.clock_shift_ns;
        if self.modifier_ns.is_some() || record.sample_offset.is_some() {
            draft
                .container_configs
                .flv
                .adjustments
                .push(ClockAdjustment {
                    record: id,
                    base_ms: self.base_ms,
                    modifier_ns: self.modifier_ns,
                    sample_offset: record.sample_offset,
                });
            draft.frame_times.insert(
                id,
                FrameTime {
                    domain: ClockDomain::MediaPts {
                        timescale: 1_000_000_000,
                    },
                    ticks: record.timestamp_ns,
                    elapsed_ticks: elapsed_ns.into(),
                    numerator: 1,
                    denominator: 1_000_000_000,
                },
            );
        }
        let mut sub_units = Vec::new();
        if let Some(syntax) = record.syntax
            && !record.range.is_empty()
        {
            let sub_id = SubUnitId(draft.sub_units.len() as u32);
            draft.sub_units.push(SubUnit {
                id: sub_id,
                frame_id: id,
                kind: syntax.kind,
                label: syntax.label.to_owned(),
                inspect_target: syntax.target,
                byte_range: record.range.clone(),
            });
            sub_units.push(sub_id);
        }
        let dts_ms = elapsed_ns / 1_000_000;
        draft.frames.push(MediaFrame {
            id,
            track_id: self.track_id,
            index: draft.frames.len(),
            kind: self.kind,
            codec: self.codec.clone(),
            dts_ms,
            pts_ms: dts_ms,
            cts_ms: 0,
            duration_ms: record.duration_ms,
            byte_range: packet.byte_range.clone(),
            payload_range: record.range,
            gop_index: self.gop_index,
            sub_units,
            packet_ids: vec![packet.id],
            is_corrupted: self.corrupted,
            is_error_propagated: false,
            summary: record.summary,
        });
    }
}

struct Record {
    range: Range<usize>,
    timestamp_ns: u64,
    sample_offset: Option<SampleOffset>,
    duration_ms: Option<i64>,
    syntax: Option<&'static Syntax>,
    summary: String,
}

#[cfg(test)]
mod tests;
