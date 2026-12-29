//! A transport can supply typed configuration without any configuration
//! bytes in the recording. Keep that value separate from inspectable ranges.
use std::ops::Range;

use codec_common::{
    FrameType,
    audio::{AudioConfig, AudioFormat, AudioFrameInfo},
};
use tokio_util::bytes::Bytes;
use yams_diagnostics::Diagnostic;

use super::{Binding, Syntax, binding, identify};
use crate::{CodecKind, FrameId, FrameKind, SubUnitId, ingest::IngestDraft};

#[derive(Default)]
pub struct DemuxedAudio {
    latest: Option<FrameId>,
}

pub struct DemuxedRecord {
    pub codec: CodecKind,
    pub kind: FrameKind,
    pub rate: u32,
    pub channels: u16,
    pub duration_ms: Option<i64>,
    pub damaged: bool,
    pub summary: String,
    syntax: Option<&'static Syntax>,
    configured_duration_us: Option<u64>,
}

impl DemuxedRecord {
    fn new(codec: CodecKind, kind: FrameKind, format: AudioFormat) -> Self {
        let summary = format!("Live {} {kind:?}", codec.short_name());
        Self {
            codec,
            kind,
            rate: format.sample_rate.as_hz(),
            channels: format.channels.count().into(),
            duration_ms: None,
            damaged: false,
            summary,
            syntax: None,
            configured_duration_us: None,
        }
    }

    pub fn index_units(
        &self,
        draft: &mut IngestDraft,
        frame_id: FrameId,
        range: Range<usize>,
    ) -> Vec<SubUnitId> {
        super::index_unit(draft, frame_id, range, self.syntax)
    }
}

impl DemuxedAudio {
    pub(crate) fn configuration(&self) -> Option<FrameId> {
        self.latest
    }

    pub fn configure(
        &mut self,
        draft: &mut IngestDraft,
        id: FrameId,
        format: AudioFormat,
        config: AudioConfig,
    ) -> DemuxedRecord {
        let codec = identify((&config).into());
        let mut record = DemuxedRecord::new(codec, FrameKind::Config, format);
        if let Some(provider) = binding(&record.codec)
            && let Some(project) = provider.demuxed
        {
            project(provider, Some(&config), None, &mut record);
        }
        draft.container_configs.audio_configs.insert(
            id,
            super::IndexedAudioConfig {
                config,
                duration_us: record.configured_duration_us,
            },
        );
        self.latest = Some(id);
        record
    }

    pub fn sample(
        &self,
        draft: &IngestDraft,
        frame: &AudioFrameInfo,
        payload: &Bytes,
    ) -> DemuxedRecord {
        let codec = identify(frame.codec_id);
        let kind = if frame.frame_type == FrameType::CodedFrames {
            FrameKind::Audio
        } else {
            FrameKind::Signaling
        };
        let mut record = DemuxedRecord::new(codec, kind, frame.format);
        record.summary = format!(
            "Live {} {:?} ({}B)",
            record.codec.short_name(),
            frame.frame_type,
            payload.len()
        );
        if kind != FrameKind::Audio {
            return record;
        }
        record.duration_ms = frame.duration_nano.and_then(|ns| {
            ns.get()
                .is_multiple_of(1_000_000)
                .then_some((ns.get() / 1_000_000) as i64)
        });
        if let Some(provider) = binding(&record.codec)
            && let Some(project) = provider.demuxed
        {
            let config = self
                .latest
                .and_then(|id| draft.container_configs.audio_configs.get(&id))
                .map(|negotiated| &negotiated.config)
                .filter(|c| provider.common.contains(&(*c).into()));
            record.syntax = provider.packet(config);
            project(provider, config, Some(payload), &mut record);
        }
        record
    }
}

pub(super) type Project = fn(&Binding, Option<&AudioConfig>, Option<&Bytes>, &mut DemuxedRecord);

pub(super) fn aac(
    _: &Binding,
    config: Option<&AudioConfig>,
    data: Option<&Bytes>,
    record: &mut DemuxedRecord,
) {
    if let Some(config) = config
        && let Ok(format) = config.audio_format()
    {
        record.rate = format.sample_rate.as_hz();
        record.channels = format.channels.count().into();
    }
    if data.is_none()
        && let Some(AudioConfig::AAC(asc)) = config
    {
        record.configured_duration_us = crate::index::audio::configured_duration(asc);
    }
    record.damaged = data.is_some_and(Bytes::is_empty);
}

pub(super) fn opus(
    _: &Binding,
    config: Option<&AudioConfig>,
    data: Option<&Bytes>,
    record: &mut DemuxedRecord,
) {
    record.rate = 48_000;
    let layout = super::opus_layout(config)
        .filter(|layout| layout.channels.is_some() || record.channels <= 2);
    let Some(layout) = layout else {
        record.codec = CodecKind::Unknown("Opus multistream".into());
        record.syntax = None;
        record.summary = "Live Opus multistream".into();
        if let Some(AudioConfig::Opus(c)) = config {
            record.channels = c.channels.count().into();
        }
        return;
    };
    if let Some(channels) = layout.channels {
        record.channels = channels;
    }
    let Some(data) = data else { return };
    match super::opus_packet(data, layout) {
        Ok(packet) => {
            record.channels = packet.channels;
            record.duration_ms = record.duration_ms.or_else(|| packet.milliseconds());
            record.summary = format!(
                "Live Opus Audio ({}B · {} ch · {})",
                data.len(),
                record.channels,
                packet.duration
            );
        }
        Err(error) => {
            record.damaged = true;
            record.summary = format!("Live Opus · {}", error.diagnostic_or("opus.packet").code());
        }
    }
}

pub(super) fn inband(
    provider: &Binding,
    config: Option<&AudioConfig>,
    data: Option<&Bytes>,
    record: &mut DemuxedRecord,
) {
    let Some(bytes) = data else { return };
    let framing = provider.framing.expect("self-describing audio");
    match framing.read(bytes.clone()) {
        Ok(info) => {
            record.rate = info.rate;
            record.channels = info.channels.into();
            record.damaged = config.is_some_and(|c| match c {
                AudioConfig::Eac3(_) => !c.matches_inband(&info.config),
                _ => !c.same_decoder_config(&info.config),
            });
            record.duration_ms = record
                .duration_ms
                .or_else(|| Some(i64::from(info.samples * 1000 / info.rate)));
            record.summary = format!(
                "Live {} · {} Hz · {} ch · {} bit/s",
                record.codec.short_name(),
                info.rate,
                info.channels,
                info.bitrate
            );
            if record.damaged {
                record.summary.push_str(" · configuration mismatch");
            }
        }
        Err(error) => {
            record.damaged = true;
            record.summary = format!("Live {} · {}", record.codec.short_name(), error.report());
        }
    }
}

pub(super) fn sample_audio(
    _provider: &Binding,
    _config: Option<&AudioConfig>,
    data: Option<&Bytes>,
    record: &mut DemuxedRecord,
) {
    let Some(bytes) = data else { return };
    if bytes.is_empty() {
        record.damaged = true;
        return;
    }
    let samples_per_byte = if record.codec.id() == Some(crate::codecs::G722_ID) {
        2u64
    } else {
        1u64
    };
    let rate = if record.codec.id() == Some(crate::codecs::G722_ID) {
        16_000u32
    } else {
        8_000u32
    };
    record.rate = rate;
    record.channels = 1;
    record.duration_ms = record
        .duration_ms
        .or_else(|| Some((bytes.len() as u64 * samples_per_byte * 1000 / u64::from(rate)) as i64));
    record.summary = format!(
        "Live {} · {} Hz · 1 ch ({}B)",
        record.codec.short_name(),
        rate,
        bytes.len()
    );
}
