//! ISO FLAC 0.0.4 §§3.3.1–3.3.6. The sample entry carries a compatibility
//! rate. The native metadata supplies the exact clock and channel order.
use super::description::LocalDescriptionError;
use codec_flac::{AudioFormat, Frame, FrameBoundary, Metadata, Speaker, StreamInfo};
use media_core::sample::SampleClock;
use mp4_formats::boxes::AudioSampleEntryHeader;
use std::ops::Range;
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith};
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

/// Only effective playback data survives indexing. Large tags and pictures
/// remain in the original byte source for explicit inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacConfig {
    info: StreamInfo,
    format: AudioFormat,
    layout: Box<[Speaker]>,
}
impl FlacConfig {
    pub const fn stream_info(&self) -> &StreamInfo {
        &self.info
    }
    pub const fn format(&self) -> AudioFormat {
        self.format
    }
    pub fn layout(&self) -> &[Speaker] {
        &self.layout
    }

    pub(super) fn parse(
        audio: &AudioSampleEntryHeader,
        raw: Bytes,
    ) -> Result<Self, LocalDescriptionError> {
        let metadata = Metadata::decode_exact(raw)?;
        let info = *metadata.stream_info();
        let format = info.audio_format()?;
        let channels = u16::from(format.channels());
        let depth = u16::from(format.bits_per_sample());
        let rate = format.sample_rate().get();
        if audio.channel_count != channels || audio.sample_size != depth || !agrees(audio, rate) {
            return Err(LocalDescriptionError::FlacEntry {
                entry_channels: audio.channel_count,
                channels,
                entry_bits: audio.sample_size,
                bits: depth,
                entry_hz: audio.sample_rate_hz,
                hz: rate,
            });
        }
        let layout = metadata.channel_layout()?.into_boxed_slice();
        Ok(Self {
            info,
            format,
            layout,
        })
    }
}

fn agrees(audio: &AudioSampleEntryHeader, rate: u32) -> bool {
    if audio.has_sampling_rate_box() {
        return audio.sample_rate_hz == rate;
    }
    let fixed = audio.sample_rate_fixed();
    let regular = AudioSampleEntryHeader::compatible_rate_fixed(rate);
    if fixed == regular {
        return true;
    }
    // A non-integral division can also be written as the saturated ISO
    // FLAC placeholder or with the fractional Hz discarded (FFmpeg).
    const INTEGER_BITS: u32 = (u16::MAX as u32) << 16;
    let floor = regular & INTEGER_BITS;
    floor != regular && (fixed == floor || fixed == INTEGER_BITS)
}

/// Position of a verified packet in the native stream, before any edit.
/// The boundary selects the same last-block validation during random access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlacSample {
    span: Range<u64>,
    boundary: FrameBoundary,
}
impl FlacSample {
    pub fn samples(&self) -> Range<u64> {
        self.span.clone()
    }
    pub const fn boundary(&self) -> FrameBoundary {
        self.boundary
    }
    pub(super) fn count(&self) -> u64 {
        self.span.end - self.span.start
    }

    fn read(
        bytes: Bytes,
        config: &FlacConfig,
        clock: SampleClock,
        physical: Option<FrameBoundary>,
        expected: Option<u64>,
    ) -> Result<Option<Self>, SampleError> {
        let info = config.stream_info();
        let frame = Frame::decode_with_exact(bytes, info)?;
        let header = frame.header();
        let block = header.block_size();
        let rate = config.format.sample_rate().get();
        if clock.timescale.get() != rate || clock.duration != u32::from(block) {
            return Err(SampleError::Clock {
                timescale: clock.timescale.get(),
                duration: clock.duration,
                rate,
                block,
            });
        }
        let boundary = match physical {
            Some(proven) => Some(proven),
            None => header.declared_boundary(info)?,
        };
        // A short block without a known end cannot be played yet. Validate
        // all other constraints, including its native number and byte bounds.
        let unconfirmed = boundary.is_none() && block < *info.block_sizes().start();
        let boundary = boundary.unwrap_or(if unconfirmed {
            FrameBoundary::Last
        } else {
            FrameBoundary::Interior
        });
        let span = frame.sample_range(boundary)?;
        if let Some(expected) = expected
            && span.start != expected
        {
            return Err(SampleError::Discontinuity {
                expected,
                actual: span.start,
            });
        }
        Ok((!unconfirmed).then_some(Self { span, boundary }))
    }
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub(super) enum SampleError {
    #[error("Invalid FLAC frame")]
    #[context(from=codec_flac::FlacError, diagnostic)]
    Frame,
    #[error("FLAC sample and MP4 clock disagree")]
    Clock {
        timescale: u32,
        duration: u32,
        rate: u32,
        block: u16,
    },
    #[error("FLAC sample numbers are discontinuous")]
    Discontinuity { expected: u64, actual: u64 },
}
impl Diagnostic for SampleError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Frame(ref e) => e.diagnostic_or("mp4.flac_frame"),
            Self::Clock {
                timescale,
                duration,
                rate,
                block,
            } => reason!("mp4.flac_clock", timescale, duration, rate, block),
            Self::Discontinuity { expected, actual } => {
                reason!("mp4.flac_position", expected, actual)
            }
        })
    }
}

/// Native numbering is continuous only within one uninterrupted binding.
/// A presentation edit or the end of a capture cannot prove a final block.
#[derive(Default)]
pub(super) struct Sequence {
    flat_tail: Option<SampleClock>,
    next: Option<u64>,
}
impl Sequence {
    pub(super) fn flat_tail(&mut self, last: SampleClock) {
        self.flat_tail = Some(last);
    }
    pub(super) fn interrupt(&mut self) {
        self.next = None;
    }
    pub(super) fn check(
        &mut self,
        raw: Bytes,
        config: &FlacConfig,
        clock: SampleClock,
    ) -> Result<Option<FlacSample>, SampleError> {
        let physical = self.flat_tail.map(|last| {
            if last == clock {
                FrameBoundary::Last
            } else {
                FrameBoundary::Interior
            }
        });
        let frame = FlacSample::read(raw, config, clock, physical, self.next.take())?;
        self.next = frame.as_ref().map(|f| f.span.end);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_sample_rates_use_native_precision_and_a_checked_compatibility_rate() {
        let agrees_with = |entry, rate| agrees(&AudioSampleEntryHeader::new(2, entry), rate);
        assert!(agrees_with(48000, 192000));
        assert!(agrees_with(44100, 88200));
        assert!(!agrees_with(24000, 192000));
        assert!(!agrees_with(1, 96000));
        assert!(!agrees_with(65535, 96000));
        assert!(agrees_with(48000, 96001));
        assert!(agrees_with(65535, 96001));
        assert!(!agrees_with(22050, 44100));
        let srat = AudioSampleEntryHeader::with_sampling_rate_box(2, 96001).unwrap();
        assert!(agrees(&srat, 96001));
        assert!(!agrees(&srat, 96000));
    }
}
