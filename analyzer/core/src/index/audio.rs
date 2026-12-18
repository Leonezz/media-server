//! Audio coverage for cross-track seeks. Parse each FLV configuration once
//! and keep its duration with the historical configuration ID.
use super::*;
use crate::CodecKind;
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

impl AnalysisSession {
    /// Duration of a coded access unit, rounded up to the next microsecond.
    /// This bounds cross-track seeks. Only actual decoded spans certify PCM.
    pub fn audio_duration_us(&self, id: FrameId) -> Option<u64> {
        let frame = self.frame(id).filter(|f| f.kind == FrameKind::Audio)?;
        if let Some(duration) = self.mp4_record(id).and_then(|r| r.duration_us()) {
            return Some(duration);
        }
        let fallback = frame
            .duration_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .and_then(|ms| ms.checked_mul(1000));
        match (&frame.codec, self.format) {
            (CodecKind::Aac, InputFormat::Flv | InputFormat::Mp4) => {
                let Some(header) = self.config_before(frame.track_id, id) else {
                    return fallback;
                };
                self.index.aac_duration.get(&header.id).copied()
            }
            (CodecKind::Aac, InputFormat::AacAdts) => {
                let header = codec_aac::adts::AdtsHeader::parse(
                    self.source.slice(frame.byte_range.clone()).ok()?,
                )
                .ok()?;
                samples(1024 * header.block_count() as u64, header.sample_rate)
            }
            (CodecKind::Opus, _) if fallback.is_none() => {
                if self.flv_config_at(frame.byte_range.start).opus_multistream {
                    return None;
                }
                let packet = codec_opus::packet::OpusPacketSummary::inspect(
                    &self.source.slice_bytes(frame.payload_range.clone()).ok()?,
                )
                .ok()?;
                samples(u64::from(packet.total_samples_48k()), 48_000)
            }
            _ => fallback,
        }
    }
}
