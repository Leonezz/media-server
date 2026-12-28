//! Apple Lossless in a bounded MP4 sound description. The decoder cookie,
//! not the legacy 16.16 compatibility header, owns the native PCM format.
use std::ops::Range;

use codec_alac::{ChannelLayoutTag, MagicCookie, Packet, SpecificConfig};
use media_core::sample::SampleClock;
use mp4_formats::{
    boxes::{
        AlacSpecificBox, AudioSampleEntryHeader, ChannelLayoutBox, QuickTimeChannelLayout,
        QuickTimeLayoutTag,
    },
    fourcc::FourCC,
};
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireDecodeWith};
use yams_diagnostics::{Diagnostic, Reason, reason, typed_causes, with_context};

use super::description::LocalDescriptionError;

/// The order of independent decoder outputs. Unlabelled multichannel
/// files retain discrete indices, as specified by the ALAC cookie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlacLayout {
    Named(ChannelLayoutTag),
    /// Core Audio MPEG 3.0 A (left, right, center) has no ALAC cookie tag.
    Mpeg3_0A,
    Discrete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlacConfig {
    specific: SpecificConfig,
    layout: AlacLayout,
}

impl AlacConfig {
    pub const fn specific(&self) -> &SpecificConfig {
        &self.specific
    }

    pub const fn layout(&self) -> AlacLayout {
        self.layout
    }

    pub(super) fn parse(
        audio: &AudioSampleEntryHeader,
        alac: &AlacSpecificBox,
        chan: Option<&QuickTimeChannelLayout>,
        chnl: Option<&ChannelLayoutBox>,
    ) -> Result<Self, LocalDescriptionError> {
        use LocalDescriptionError as Error;
        let cookie = MagicCookie::decode_exact(alac.cookie().clone())?;
        let specific = *cookie.specific();
        specific.check_packet_channels()?;
        let channels = specific.num_channels.get();
        let hz = specific.sample_rate.get();
        // Core Audio writes stereo/16/44100 compatibility values even
        // for multichannel high-resolution M4A. Only explicit rate records
        // constrain the native clock.
        if let Some(entry_hz) = audio.explicit_sample_rate_hz()
            && entry_hz != f64::from(hz)
        {
            return Err(Error::AlacRate { entry_hz, hz });
        }
        let check_channels = |declared| {
            if declared == u16::from(channels) {
                Ok(())
            } else {
                Err(Error::AlacChannels { declared, channels })
            }
        };
        if let Some(declared) = audio.explicit_channel_count() {
            check_channels(declared)?;
        }
        let layout = match (cookie.layout(), chan, chnl) {
            (None, None, None) => match channels {
                1 => AlacLayout::Named(ChannelLayoutTag::Mono),
                2 => AlacLayout::Named(ChannelLayoutTag::Stereo),
                _ => AlacLayout::Discrete,
            },
            (Some(layout), None, None) => AlacLayout::Named(layout.tag),
            (None, Some(layout), None) => {
                check_channels(layout.channel_count())?;
                // Core Audio 3.0 A and the legacy ALAC 3.0 B cookie
                // share an integer code, but not a speaker order.
                match layout.tag {
                    QuickTimeLayoutTag::MPEG_3_0_A => AlacLayout::Mpeg3_0A,
                    QuickTimeLayoutTag::MPEG_3_0_B => AlacLayout::Named(ChannelLayoutTag::Mpeg3_0B),
                    QuickTimeLayoutTag(value) => {
                        AlacLayout::Named(ChannelLayoutTag::try_from(value).map_err(|_| {
                            Error::AlacLayout {
                                record: FourCC::CHAN,
                                value,
                            }
                        })?)
                    }
                }
            }
            (None, None, Some(layout)) => {
                return Err(Error::AlacLayout {
                    record: FourCC::CHNL,
                    value: u32::from(layout.defined_layout.unwrap_or_default()),
                });
            }
            _ => return Err(Error::DuplicateAlacLayout),
        };
        Ok(Self { specific, layout })
    }

    /// Reuse the same sample and clock checks at ingest and on random access.
    /// ALAC packets carry a count but no absolute number. Derive the native
    /// position from the unedited source clock, never from rounded timestamps.
    pub fn packet(
        &self,
        raw: Bytes,
        clock: SampleClock,
    ) -> Result<(Packet, Range<u64>), AlacSampleError> {
        let packet = Packet::decode_with_exact(raw, &self.specific)?;
        let span = native_span(
            clock,
            self.specific.sample_rate.get(),
            packet.samples_per_channel(),
        )?;
        Ok((packet, span))
    }
}

// A 90 kHz media clock may alternate packet durations even when every
// packet has the same sample count. Validate absolute boundaries in the
// original timebase. A rounded duration by itself can drift by a sample.
fn native_span(clock: SampleClock, rate: u32, samples: u32) -> Result<Range<u64>, AlacSampleError> {
    let timescale = clock.timescale.get();
    let duration = clock.duration;
    let off_grid = || AlacSampleError::Position {
        dts: clock.dts,
        timescale,
        rate,
    };
    let mismatch = || AlacSampleError::Clock {
        timescale,
        duration,
        rate,
        samples,
    };
    let dts = u128::from(clock.dts);
    let start = super::to_pcm(clock, rate, dts);
    let end = start + u128::from(samples);
    let tick = u128::from(rate);
    let sample = u128::from(timescale);
    let error = |n: u128, t: u128| (n * sample).abs_diff(t * tick);
    let start_error = error(start, dts);
    let end_error = error(end, dts + u128::from(duration));
    if timescale < rate {
        // More than one native sample can land on a tick. Accept exact
        // endpoints only, and distinguish ambiguity from a false duration.
        if error(samples.into(), duration.into()) >= tick {
            return Err(mismatch());
        }
        if start_error != 0 || end_error != 0 {
            return Err(off_grid());
        }
    } else {
        // At most half a tick per endpoint. Both half-tick tie rules are valid.
        if 2 * start_error > tick {
            return Err(off_grid());
        }
        if 2 * end_error > tick {
            return Err(mismatch());
        }
    }
    let start = u64::try_from(start).map_err(|_| off_grid())?;
    let end = u64::try_from(end).map_err(|_| off_grid())?;
    Ok(start..end)
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum AlacSampleError {
    #[error("Cannot read Apple Lossless packet")]
    #[context(from=codec_alac::AlacError,diagnostic)]
    Packet,
    #[error("ALAC packet length and MP4 sample duration disagree")]
    Clock {
        timescale: u32,
        duration: u32,
        rate: u32,
        samples: u32,
    },
    #[error("MP4 clock does not resolve the native ALAC sample range")]
    Position { dts: u64, timescale: u32, rate: u32 },
}

impl AlacSampleError {
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Position { .. })
            || typed_causes::<codec_alac::AlacError>(self)
                .any(codec_alac::AlacError::is_unsupported)
    }
}

impl Diagnostic for AlacSampleError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Packet(ref e) => e.diagnostic_or("mp4.alac_packet"),
            Self::Clock {
                timescale,
                duration,
                rate,
                samples,
            } => reason!("mp4.alac_clock", timescale, duration, rate, samples),
            Self::Position {
                dts,
                timescale,
                rate,
            } => reason!("mp4.alac_position", dts, timescale, rate),
        })
    }
}
