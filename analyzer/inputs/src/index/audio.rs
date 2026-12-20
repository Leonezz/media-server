//! Audio coverage for cross-track seeks. Parse each FLV configuration once
//! and keep its duration with the historical configuration ID.
use super::*;
use codec_aac::mpeg4_configuration::audio_specific_config::{
    AudioSpecificConfig, SpecificConfig, audio_object_type::AudioObjectType,
};

fn samples(count: u64, rate: u32) -> Option<u64> {
    (rate > 0).then(|| (count * 1_000_000).div_ceil(u64::from(rate)))
}

pub(super) fn asc_duration(source: &crate::ByteSource, header: &crate::MediaFrame) -> Option<u64> {
    let bytes = source.slice_bytes(header.payload_range.clone()).ok()?;
    let asc = AudioSpecificConfig::parse(&bytes).ok()?;
    let SpecificConfig::Ga(config) = asc.specific_config else {
        return None;
    };
    if !matches!(
        asc.audio_object_type,
        AudioObjectType::AACMain
            | AudioObjectType::AACLC
            | AudioObjectType::AACSSR
            | AudioObjectType::AACLTP
            | AudioObjectType::ERAACLC
            | AudioObjectType::ERAACLTP
    ) {
        return None;
    }
    let rate = asc
        .sampling_frequency
        .or_else(|| asc.sampling_frequency_index.get_sampling_frequency())?;
    samples(if config.frame_length_flag { 960 } else { 1024 }, rate)
}

impl SessionIndex {
    pub(crate) fn audio_duration_us(
        &self,
        source: &crate::ByteSource,
        format: InputFormat,
        containers: &crate::ingest::ContainerConfigs,
        frame: &crate::MediaFrame,
    ) -> Option<u64> {
        if frame.kind != FrameKind::Audio {
            return None;
        }
        if let Some(duration) = containers
            .mp4
            .frames
            .get(&frame.id)
            .and_then(|r| r.duration_us())
        {
            return Some(duration);
        }
        let fallback = frame
            .duration_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| ms.checked_mul(1000));

        let Some(analyzer) = frame.codec.id().and_then(|id| self.analyzers.audio(id)) else {
            return fallback;
        };
        let configuration = self
            .navigation
            .configurations(frame.track_id)
            .and_then(|configs| {
                let i = configs
                    .partition_point(|id| *id < frame.id)
                    .checked_sub(1)?;
                Some(configs[i])
            });
        analyzer.duration_us(crate::AudioTiming {
            source,
            format,
            frame,
            configuration,
            fallback_us: fallback,
            multistream: containers.flv.at(frame.byte_range.start).opus_multistream,
        })
    }
}

use crate::{
    AnalyzerResult, AudioAnalyzer, AudioTiming, RecordContext,
    ingest::presentation::{Producers, configuration_only},
    presentation::PresentationIndex,
};

#[derive(Debug, Default, Clone)]
pub(super) struct Aac {
    configs: Producers,
    durations: HashMap<FrameId, u64>,
}
impl AudioAnalyzer for Aac {
    fn views(&self) -> &'static [ViewDescriptor] {
        const {
            &[ViewDescriptor {
                key: Key::literal("aac-duration"),
                title: "Configuration and sample duration",
                kind: ViewKind::AudioTiming,
            }]
        }
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        let RecordContext {
            format,
            source,
            frame,
            ..
        } = record;
        // A placeholder is still an indexed record, never an effective configuration.
        if format == crate::formats::FLV && frame.payload_range.is_empty() {
            return Ok(false);
        }
        self.configs.observe(graph, record, configuration_only)?;
        if frame.kind != FrameKind::Config {
            return Ok(false);
        }
        if matches!(format, crate::formats::FLV | crate::formats::MP4)
            && !frame.is_corrupted
            && let Some(duration) = asc_duration(source, frame)
        {
            self.durations.insert(frame.id, duration);
        }
        Ok(true)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        let AudioTiming {
            format,
            source,
            frame,
            configuration,
            fallback_us,
            ..
        } = timing;
        match format {
            crate::formats::FLV | crate::formats::MP4 => {
                let Some(id) = configuration else {
                    return fallback_us;
                };
                self.durations.get(&id).copied()
            }
            crate::formats::ADTS => {
                let header = codec_aac::adts::AdtsHeader::parse(
                    source.slice(frame.byte_range.clone()).ok()?,
                )
                .ok()?;
                samples(1024 * header.block_count() as u64, header.sample_rate)
            }
            _ => fallback_us,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(super) struct Opus {
    configs: Producers,
}
impl AudioAnalyzer for Opus {
    fn views(&self) -> &'static [ViewDescriptor] {
        const {
            &[ViewDescriptor {
                key: Key::literal("opus-clock"),
                title: "Packet duration and sample clock",
                kind: ViewKind::AudioTiming,
            }]
        }
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        self.configs.observe(graph, record, configuration_only)?;
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        if timing.fallback_us.is_some() || timing.multistream {
            return timing.fallback_us;
        }
        let bytes = timing
            .source
            .slice_bytes(timing.frame.payload_range.clone())
            .ok()?;
        let packet = codec_opus::packet::OpusPacketSummary::inspect(&bytes).ok()?;
        samples(u64::from(packet.total_samples_48k()), 48_000)
    }
}
