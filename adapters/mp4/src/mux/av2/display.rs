//! AV2-ISOBMFF §§3.3.2–4. CI cannot be copied into a sample. The media
//! clock carries the presentation instants, independently of mvhd and edits
//! (ISO/IEC 14496-12 §§7.4, 8.4.2, 8.6.1, 8.8.8 and 8.8.12).
use std::num::NonZeroU64;

use codec_av2::{
    assembly::{Av2CodedFrame, Av2FrameConfig, Av2Output, Av2TemporalUnit},
    content::Av2TimingInfo,
    metadata::Av2MetadataPayload as Metadata,
    obu::Av2Obu,
};
use codec_common::MediaFrameTimestamp;

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::VIDEO_TIMESCALE,
};

pub(super) fn timing(config: &Av2FrameConfig) -> Option<Av2TimingInfo> {
    config.content_interpretation()?.timing_info
}

fn has_decoder_model(obu: &Av2Obu) -> bool {
    obu.operating_point_set().is_some_and(|set| {
        set.operating_points()
            .iter()
            .any(|op| op.ops_decoder_model_info.is_some())
    })
}

fn needs_tick_units(frame: &Av2CodedFrame) -> bool {
    !frame.removal_timings().is_empty()
        || frame
            .metadata()
            .iter()
            .chain(frame.metadata_updates())
            .any(|source| {
                matches!(
                    source.unit().syntax(),
                    Some(Metadata::Timecode(_) | Metadata::TemporalPointInfo(_))
                )
            })
}

// §6.4.12. The interval is expressed in units of 1/time_scale seconds.
fn picture_interval(clock: Av2TimingInfo) -> Option<(u128, u128)> {
    let ticks = u128::from(clock.num_ticks_per_picture_minus_1?) + 1;
    Some((
        ticks * u128::from(clock.num_units_in_display_tick.get()),
        u128::from(clock.time_scale.get()),
    ))
}

pub(super) fn validate_config(config: &Av2FrameConfig) -> Mp4AdapterResult<()> {
    let Some(clock) = timing(config) else {
        return Ok(());
    };
    let seq = &config.syntax().prefix;
    if seq.decoder_model.is_some()
        || config
            .external_parameters()
            .any(|(_, obu)| has_decoder_model(obu))
    {
        return Err(Mp4AdapterError::UnsupportedCodec(
            "AV2 decoder model requires the original CI clock".into(),
        ));
    }
    if let Some((units, scale)) = picture_interval(clock) {
        // §6.4.12 defines the rate at the highest temporal layer. The
        // track cannot prove that no intermediate layer was discarded.
        if seq.max_tlayer_id != 0 {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 fixed interval requires a complete single temporal layer".into(),
            ));
        }
        if units * u128::from(VIDEO_TIMESCALE) < scale {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 fixed interval is shorter than one video media tick".into(),
            ));
        }
    }
    Ok(())
}

/// A track's phase survives keys, repeated configurations and fragment cuts.
/// Only committing a sample advances it.
#[derive(Clone, Copy)]
pub(super) enum Clock {
    Empty,
    /// At least one sample, with no fixed picture interval.
    Samples,
    /// Next expected presentation instant in nanoseconds times time_scale.
    Fixed(u128),
}

impl Clock {
    pub(super) fn prepare(
        self,
        config: &Av2FrameConfig,
        unit: &Av2TemporalUnit,
        timestamp: MediaFrameTimestamp,
    ) -> Mp4AdapterResult<(Self, Option<NonZeroU64>)> {
        let duration = timestamp.decode_duration_ns();
        let Some(clock) = timing(config) else {
            return Ok((Self::Samples, duration));
        };
        // §§6.4.1, 6.11, 6.16.7, 6.16.11 and E.4.2. A sample timeline
        // cannot recover the original tick units used by these records.
        if unit.obus().iter().any(|r| has_decoder_model(&r.obu))
            || unit.frames().iter().any(needs_tick_units)
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 timing metadata requires the original CI clock".into(),
            ));
        }
        // §6.4.12. Without equal_picture_interval there is no declared
        // distance between pictures, even when DispCT is known.
        let Some((units, scale)) = picture_interval(clock) else {
            return Ok((Self::Samples, duration));
        };
        // One output instant per complete TU, including a show-existing
        // instruction or a hidden prefix. Every previous TU on this clock
        // passed the same check, so no implicit output can be pending.
        if timestamp.pts() != timestamp.dts()
            || !matches!(
                unit.frames().last().map(|f| f.output()),
                Some(Av2Output::Immediate | Av2Output::ShowExisting)
            )
        {
            return Err(Mp4AdapterError::UnsupportedCodec(
                "AV2 fixed interval requires immediate single-layer output at CTS=DTS".into(),
            ));
        }
        let actual = u128::from(timestamp.pts()) * scale;
        let expected = match self {
            Self::Empty => actual,
            Self::Fixed(next) => next,
            Self::Samples => return Err(Mp4AdapterError::VideoConfigurationChanged),
        };
        // Quantizing the origin and this endpoint can differ by one ns.
        // Compare to the exact phase, never to the preceding rounded PTS.
        if expected.abs_diff(actual) > scale {
            return Err(Mp4AdapterError::InvalidSampleTable(
                "AV2 presentation time conflicts with equal_picture_interval".into(),
            ));
        }
        // The checked instant fits 97 bits and a single interval fits 94.
        let next = expected + units * 1_000_000_000;
        // ISO/IEC 14496-12 §8.6.1.2.3. An explicit terminal duration is
        // independent of the spacing of consecutive pictures. Without
        // lookahead, a timer can commit this prediction before the next
        // DTS arrives. Use the earliest whole ns within the tolerance.
        // A later tfdt may extend this interval (§8.8.12.1).
        let duration = match duration {
            Some(d) => d,
            None => u64::try_from(next.div_ceil(scale) - 1)
                .ok()
                .and_then(|end| end.checked_sub(timestamp.dts()))
                .and_then(NonZeroU64::new)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidSampleTable(
                        "AV2 fixed interval overflows the media clock".into(),
                    )
                })?,
        };
        Ok((Self::Fixed(next), Some(duration)))
    }
}
