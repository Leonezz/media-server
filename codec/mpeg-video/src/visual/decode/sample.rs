//! One externally bounded sample at a time. Bind the entire prefix and
//! suffix before reconstruction. A failed sample cannot activate a VOL,
//! discard the previous group, or end the sequence.
use super::{DecodedFrame, Decoder, FrameSource, History};
use crate::{
    VideoError, VideoResult,
    visual::{
        CodingType, Context, Headers,
        access::{AccessUnit, Configuration, LayerState, Timeline},
        clock::Origin,
    },
};
use bytes::Bytes;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

/// Decode complete, single-VOP samples in decoding order. Use the default
/// state for an in-band VOL. Seeking requires a new decoder and replay
/// from a suitable intra picture.
#[derive(Debug, Default)]
pub struct SampleDecoder {
    state: LayerState<Decoder>,
}

impl SampleDecoder {
    pub fn from_config(raw: Bytes) -> VideoResult<Self> {
        let headers = Headers::decode_with_exact(raw, Context::default())?;
        Self::from_configuration(Configuration::from_headers(&headers)?)
    }

    /// Initialize at the beginning of a layer, before any timing history.
    pub fn from_configuration(configuration: Configuration) -> VideoResult<Self> {
        let decoder = Decoder::try_from(configuration.layer())?;
        Ok(Self {
            state: LayerState::Active(configuration, decoder),
        })
    }

    /// Resume from an indexed boundary. Reference times are available for
    /// field prediction, but reference pictures still require replay from I.
    pub fn from_timeline(timeline: Timeline) -> VideoResult<Self> {
        match timeline.0 {
            LayerState::Headers(context) => Ok(Self {
                state: LayerState::Headers(context),
            }),
            LayerState::Active(configuration, clock) => {
                let mut decoder = Decoder::try_from(configuration.layer())?;
                decoder.history = History::from_clock(clock);
                Ok(Self {
                    state: LayerState::Active(configuration, decoder),
                })
            }
        }
    }

    /// The context for the next sample. Sequence end deactivates it.
    pub fn configuration(&self) -> Option<&Configuration> {
        self.state.configuration()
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
            decoder.history.advance_b(unit.plane(), Origin::from(unit))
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
        let headers = Headers::decode_with_exact(raw.clone(), self.state.context())?;
        let unit = self.state.for_replay(&headers)?;

        let mut replacement = unit
            .configuration_changed()
            .then(|| Self::from_configuration(unit.configuration().clone()))
            .transpose()?;
        let LayerState::Active(_, decoder) = &mut replacement.as_mut().unwrap_or(self).state else {
            return Err(VideoError::Missing {
                syntax: "video_object_layer",
            });
        };
        let result = match apply(decoder, &unit, cancelled) {
            Err(error @ (VideoError::Cancelled | VideoError::MissingReference { .. })) => {
                return Err(error);
            }
            result => result.ctx(VideoError::Unit, |error| {
                let index = unit.plane_index();
                let offset = unit.plane_range().start;
                frame!("mpeg_video.unit", index, offset).with_reason(error.diagnostic())
            })?,
        };
        if unit.next_configuration().is_none() {
            self.state = LayerState::default();
        } else if let Some(next) = replacement {
            *self = next;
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
        frame.source = FrameSource::Sample(unit.configuration().clone());
        Ok(frame)
    }
}
