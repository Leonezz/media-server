//! Audio coverage for cross-track seeks. Parse each FLV configuration once
//! and keep its duration with the historical configuration ID.
use super::*;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

fn samples(count: u64, rate: u32) -> Option<u64> {
    (rate > 0).then(|| (count * 1_000_000).div_ceil(u64::from(rate)))
}

pub(super) fn asc_duration(source: &crate::ByteSource, header: &crate::MediaFrame) -> Option<u64> {
    let bytes = source.slice_bytes(header.payload_range.clone()).ok()?;
    let asc = AudioSpecificConfig::parse(&bytes).ok()?;
    configured_duration(&asc)
}

/// Preserve independently readable metadata even for an unsupported profile.
pub(crate) fn aac_output(asc: &AudioSpecificConfig) -> (Option<u32>, Option<u16>) {
    match codec_common::audio::AudioFormat::try_from(asc) {
        Ok(format) => (
            Some(format.sample_rate.as_hz()),
            Some(format.channels.count().into()),
        ),
        Err(_) => (
            asc.sampling_frequency
                .or_else(|| asc.sampling_frequency_index.get_sampling_frequency()),
            asc.core_channels().map(u16::from),
        ),
    }
}

pub(crate) fn configured_duration(asc: &AudioSpecificConfig) -> Option<u64> {
    samples(asc.output_samples_per_frame()?.into(), aac_output(asc).0?)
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
        if let Some(span) = containers.ogg.audible.get(&frame.id) {
            return samples(u64::from(span.count()), span.rate());
        }
        if let Some(sample) = containers.matroska.sample(frame.id) {
            if let Some(span) = sample.audible {
                return samples(u64::from(span.count()), span.rate());
            }
            return sample.duration_ns.map(|ns| ns / 1000);
        }
        if let Some((rate, count)) = containers.elementary.clock(frame.id) {
            return samples(count.into(), rate);
        }
        if let Some(record) = containers.pcap.audio(frame.id) {
            return samples(u64::from(record.info.samples), record.info.rate);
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
        let configured_duration_us =
            configuration.and_then(|id| containers.audio_configs.get(&id)?.duration_us);
        analyzer.duration_us(crate::AudioTiming {
            source,
            format,
            frame,
            configuration,
            configured_duration_us,
            fallback_us: fallback,
        })
    }
}

use crate::{
    AnalyzerResult, AudioAnalyzer, AudioTiming, Key, RecordContext, ViewDescriptor, ViewKind,
    ingest::presentation::Producers, presentation::PresentationIndex,
};

#[derive(Debug, Default, Clone)]
pub(crate) struct Aac {
    configs: Producers,
    durations: HashMap<FrameId, u64>,
}
impl AudioAnalyzer for Aac {
    fn properties(
        &self,
        session: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<crate::AudioProperties> {
        if self.configuration_in_sample(session.format) {
            let header = codec_aac::adts::AdtsHeader::parse(
                session.source.slice(frame.byte_range.clone()).ok()?,
            )
            .ok()?;
            return Some(crate::AudioProperties {
                programs: Vec::new(),
                sample_rate: Some(header.sample_rate),
                channels: header.channels().or_else(|| {
                    let codec_common::audio::AudioConfig::AAC(asc) =
                        crate::effective_audio_config(session, frame.id)?
                    else {
                        return None;
                    };
                    asc.core_channels().map(u16::from)
                }),
                bit_rate: None,
            });
        }
        let asc = if let Some(codec_common::audio::AudioConfig::AAC(asc)) =
            crate::effective_audio_config(session, frame.id)
        {
            std::borrow::Cow::Borrowed(asc.as_ref())
        } else {
            let header = session.frame(session.sample_binding(frame).configuration?)?;
            std::borrow::Cow::Owned(
                AudioSpecificConfig::parse(
                    session.source.slice(header.payload_range.clone()).ok()?,
                )
                .ok()?,
            )
        };
        let (sample_rate, channels) = aac_output(&asc);
        Some(crate::AudioProperties {
            programs: Vec::new(),
            sample_rate,
            channels,
            bit_rate: None,
        })
    }
    fn configuration_in_sample(&self, format: InputFormat) -> bool {
        format == crate::formats::ADTS
    }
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
        self.configs.record(graph, record)?;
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
        if let Some(duration) = timing.configured_duration_us {
            return Some(duration);
        }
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
pub(crate) struct Opus {
    configs: Producers,
}
impl AudioAnalyzer for Opus {
    fn properties(
        &self,
        session: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<crate::AudioProperties> {
        // A declared mapping fixes the output count even if negotiation
        // produced no physical header. Without one, use the current TOC.
        let config = crate::effective_audio_config(session, frame.id);
        let channels = if let Some(codec_common::audio::AudioConfig::Opus(mapping)) = config
            && mapping.channel_mapping.is_some()
        {
            mapping.channels.count()
        } else if let Some(header) = session
            .audio_configuration(frame.id)
            .and_then(|id| session.frame(id))
        {
            if let Some(codec_common::audio::AudioConfig::Opus(mapping)) = config {
                mapping.channels.count()
            } else {
                use wire_codec::WireDecode;
                codec_opus::head::OpusHead::decode_exact(
                    session
                        .source
                        .slice_bytes(header.payload_range.clone())
                        .ok()?,
                )
                .ok()?
                .output_channel_count
                .get()
            }
        } else {
            codec_opus::packet::OpusPacketSummary::inspect(
                session.source.slice(frame.payload_range.clone()).ok()?,
            )
            .ok()?
            .toc
            .channels()
            .get()
        };
        Some(crate::AudioProperties {
            programs: Vec::new(),
            sample_rate: Some(48_000),
            channels: Some(channels.into()),
            bit_rate: None,
        })
    }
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
        self.configs.record(graph, record)?;
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        if timing.fallback_us.is_some() || timing.frame.sub_units.is_empty() {
            return timing.fallback_us;
        }
        let bytes = timing
            .source
            .slice_bytes(timing.frame.payload_range.clone())
            .ok()?;
        if timing.frame.is_corrupted {
            return None;
        }
        // The reader validated all self-delimited streams. Their shared
        // duration is recoverable from the first header, including 2.5 ms.
        let count = codec_opus::packet::OpusPacketSummary::samples_48k_from_header(&bytes).ok()?;
        samples(u64::from(count), 48_000)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Fixed {
    framing: crate::audio::Framing,
    configs: Producers,
}

impl Fixed {
    pub fn new(framing: crate::audio::Framing) -> Self {
        Self {
            framing,
            configs: Producers::default(),
        }
    }
}

impl AudioAnalyzer for Fixed {
    fn properties(
        &self,
        session: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<crate::AudioProperties> {
        let bytes = session.sample_bytes(frame, 4096).ok()?;
        let info = (self.framing.parse)(bytes).ok()?.info;
        Some(crate::AudioProperties {
            programs: Vec::new(),
            sample_rate: Some(info.rate),
            channels: Some(info.channels.into()),
            bit_rate: Some(info.bitrate),
        })
    }
    fn configuration_in_sample(&self, _format: InputFormat) -> bool {
        true
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        self.framing.views
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        self.configs.record(graph, record)?;
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        if timing.frame.is_corrupted {
            return timing.fallback_us;
        }
        let data = timing
            .source
            .slice_bytes(timing.frame.payload_range.clone())
            .ok()?;
        // Corruption may leave a container duration but no verifiable sample clock.
        let Ok(info) = self.framing.read(data) else {
            return timing.fallback_us;
        };
        samples(u64::from(info.samples), info.rate)
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SampleAudio {
    pub(crate) rate: u32,
    pub(crate) samples_per_byte: u64,
    pub(crate) bitrate: u32,
    pub(crate) configs: Producers,
}

impl AudioAnalyzer for SampleAudio {
    fn properties(
        &self,
        _session: &AnalysisSession,
        _frame: &crate::MediaFrame,
    ) -> Option<crate::AudioProperties> {
        Some(crate::AudioProperties {
            programs: Vec::new(),
            sample_rate: Some(self.rate),
            channels: Some(1),
            bit_rate: Some(self.bitrate),
        })
    }
    fn configuration_in_sample(&self, _format: InputFormat) -> bool {
        false
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        &[]
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        self.configs.record(graph, record)?;
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        if timing.frame.is_corrupted || timing.frame.payload_range.is_empty() {
            return timing.fallback_us;
        }
        let sample_count =
            (timing.frame.payload_range.len() as u64).checked_mul(self.samples_per_byte)?;
        samples(sample_count, self.rate)
    }
}
