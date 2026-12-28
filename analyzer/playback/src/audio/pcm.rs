//! Signed integer samples measured before conversion to the playback signal.
use std::ops::Range;

use super::ChannelLayout;

/// Unscaled, interleaved decoder output for one lossless access unit.
/// A selected sample must come from this buffer, since a normalized f32
/// cannot represent every 32-bit integer.
#[derive(Clone, PartialEq, Eq)]
pub struct IntegerPcm {
    first: u64,
    layout: ChannelLayout,
    bits_per_sample: u8,
    values: Vec<i32>,
}

impl std::fmt::Debug for IntegerPcm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IntegerPcm")
            .field("first", &self.first)
            .field("channels", &self.layout.len())
            .field("bits_per_sample", &self.bits_per_sample)
            .field("values", &self.values.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IntegerPcmError {
    #[error("The native sample range and channel layout disagree with integer PCM")]
    Shape,
    #[error("Invalid integer PCM precision {0}")]
    Precision(u8),
    #[error("Integer PCM exceeds its declared precision at interleaved index {0}")]
    Sample(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntegerSample {
    pub value: i32,
    pub bits_per_sample: u8,
    /// Zero-based per-channel index in the coded stream, before edits.
    pub native_index: u64,
}

impl IntegerPcm {
    pub fn try_new(
        native: Range<u64>,
        layout: &ChannelLayout,
        bits_per_sample: u8,
        values: Vec<i32>,
    ) -> Result<Self, IntegerPcmError> {
        if layout.is_empty()
            || native.is_empty()
            || native
                .end
                .checked_sub(native.start)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| n.checked_mul(layout.len()))
                != Some(values.len())
        {
            return Err(IntegerPcmError::Shape);
        }
        if !(1..=32).contains(&bits_per_sample) {
            return Err(IntegerPcmError::Precision(bits_per_sample));
        }
        let limit = 1i64 << (bits_per_sample - 1);
        if let Some(index) = values
            .iter()
            .position(|&v| !(-limit..limit).contains(&i64::from(v)))
        {
            return Err(IntegerPcmError::Sample(index));
        }
        Ok(Self {
            first: native.start,
            layout: layout.clone(),
            bits_per_sample,
            values,
        })
    }

    fn scale(&self) -> f32 {
        1.0 / (1u32 << (self.bits_per_sample - 1)) as f32
    }

    pub fn normalized(&self) -> Vec<f32> {
        let scale = self.scale();
        self.values.iter().map(|&n| n as f32 * scale).collect()
    }
}

impl crate::AudioAnalysis {
    /// Return only a measured sample with matching geometry and scale.
    pub fn integer_sample(&self, channel: usize, index: usize) -> Option<IntegerSample> {
        let pcm = self.probe.as_ref()?.integer_pcm.as_ref()?;
        let channels = pcm.layout.len();
        if channels != self.channels.len()
            || pcm.layout != self.layout
            || self.samples_per_channel != pcm.values.len() / channels
            || channel >= channels
            || index >= self.samples_per_channel
        {
            return None;
        }
        let value = pcm.values[index * channels + channel];
        (self.sample(channel, index)? == value as f32 * pcm.scale()).then_some(IntegerSample {
            value,
            bits_per_sample: pcm.bits_per_sample,
            native_index: pcm.first + index as u64,
        })
    }
}
