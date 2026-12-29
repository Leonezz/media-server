//! One externally bounded sample at a time. Bind the entire prefix and
//! suffix before reconstruction. A failed sample cannot activate a VOL,
//! discard the previous group, or end the sequence.
use super::{DecodedFrame, Decoder};
use crate::{
    VideoError, VideoResult,
    visual::{
        CodingType, Context, Headers,
        access::{AccessUnit, Configuration, Timeline},
        clock::{Clock, Origin},
    },
};
use bytes::Bytes;
use wire_codec::WireDecodeWith;

#[derive(Debug)]
struct Active {
    configuration: Configuration,
    decoder: Decoder,
}

impl Active {
    fn new(configuration: Configuration, clock: Clock) -> VideoResult<Self> {
        let mut decoder = Decoder::try_from(configuration.layer())?;
        decoder.history.clock = clock;
        Ok(Self {
            configuration,
            decoder,
        })
    }
}

/// Decode complete, single-VOP samples in decoding order. Use the default
/// state for an in-band VOL. Seeking requires a new decoder and replay
/// from a suitable intra picture.
#[derive(Debug, Default)]
pub struct SampleDecoder {
    active: Option<Active>,
}

impl SampleDecoder {
    pub fn from_config(raw: Bytes) -> VideoResult<Self> {
        let headers = Headers::decode_with_exact(raw, Context::default())?;
        Self::from_configuration(Configuration::from_headers(&headers)?)
    }

    /// Initialize at the beginning of a layer, before any timing history.
    pub fn from_configuration(configuration: Configuration) -> VideoResult<Self> {
        Self::from_timeline(configuration.into())
    }

    /// Resume from an indexed boundary. Reference times are available for
    /// field prediction, but reference pictures still require replay from I.
    pub fn from_timeline(timeline: Timeline) -> VideoResult<Self> {
        let active = timeline
            .0
            .map(|(config, clock)| Active::new(config, clock))
            .transpose()?;
        Ok(Self { active })
    }

    /// The context for the next sample. Sequence end deactivates it.
    pub fn configuration(&self) -> Option<&Configuration> {
        self.active.as_ref().map(|a| &a.configuration)
    }

    /// Reconstruct one picture. Header bit ranges refer to the input
    /// sample, including any configuration and group prefix.
    pub fn decode(
        &mut self,
        raw: Bytes,
        cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        self.with_sample(&raw, cancelled, |decoder, unit, cancelled| {
            decoder.reconstruct_sample(&raw, unit, cancelled)
        })
    }

    /// Replay towards another picture. Validate and reconstruct I/P
    /// references. Read B headers for timing without validating their
    /// texture or requiring a previous group at a random-access point.
    pub fn advance_references(
        &mut self,
        raw: Bytes,
        cancelled: impl FnMut() -> bool,
    ) -> VideoResult<()> {
        self.with_sample(&raw, cancelled, |decoder, unit, mut cancelled| {
            if unit.plane().vop_coding_type != CodingType::Bidirectional {
                return decoder.reconstruct_sample(&raw, unit, cancelled).map(drop);
            }
            if cancelled() {
                return Err(VideoError::Cancelled);
            }
            decoder
                .history
                .clock
                .advance_b(unit.plane(), Origin::from(unit))
        })
    }

    fn with_sample<T, F: FnMut() -> bool>(
        &mut self,
        raw: &Bytes,
        mut cancelled: F,
        apply: impl FnOnce(&mut Decoder, &AccessUnit<'_>, F) -> VideoResult<T>,
    ) -> VideoResult<T> {
        if cancelled() {
            return Err(VideoError::Cancelled);
        }
        let context = self
            .configuration()
            .map(Configuration::context)
            .unwrap_or_default();
        let headers = Headers::decode_with_exact(raw.clone(), context)?;
        let unit = AccessUnit::for_replay(&headers, self.configuration())?;
        let mut replacement = if unit.resets_references() {
            let previous = self.active.as_ref().map(|a| a.decoder.history.clock);
            Some(Active::new(
                unit.configuration().clone(),
                Clock::restart(&unit, previous),
            )?)
        } else {
            None
        };
        let active = replacement
            .as_mut()
            .or(self.active.as_mut())
            .ok_or(VideoError::Missing {
                syntax: "video_object_layer",
            })?;
        let result = apply(&mut active.decoder, &unit, cancelled)?;
        if unit.next_configuration().is_none() {
            self.active = None;
        } else if replacement.is_some() {
            self.active = replacement;
        }
        Ok(result)
    }
}

impl Decoder {
    fn reconstruct_sample(
        &mut self,
        raw: &Bytes,
        unit: &AccessUnit<'_>,
        cancelled: impl FnMut() -> bool,
    ) -> VideoResult<DecodedFrame> {
        let mut frame =
            self.decode_at(raw.slice(unit.plane_range()), Origin::from(unit), cancelled)?;
        // The bounded VOP decoder sees only the suffix. Return the header
        // from the same syntax reader positioned in the complete sample.
        frame.header = unit.plane().clone();
        Ok(frame)
    }
}
