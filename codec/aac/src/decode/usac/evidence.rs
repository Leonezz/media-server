//! Measurements from the same inverse transforms that produce the PCM.
//! Ranges identify whole coded elements. A stereo pair has one shared
//! source even when its two reconstructed spectra differ.
use std::ops::Range;

use bytes::Bytes;

use super::{BankInput, Channel, ChannelSource, DecodeError, Decoder, IcsInfo, Overlap};
use crate::decode::{SbrEvidence, WindowInput, WindowSpan, filterbank::Windowing};

/// One outer access unit. Embedded pre-roll never emits a second frame.
pub struct DecodedFrame {
    /// Interleaved in configured element order, with no presentation edits.
    pub pcm: Vec<f32>,
    /// One entry per output channel, in the same order as the PCM.
    pub channels: Vec<ChannelEvidence>,
    /// Transmitted SBR data in output order. Use `SbrEvidence::channel`
    /// for the PCM index, since LFE channels carry no SBR data.
    pub sbr: Vec<SbrEvidence>,
}

/// The core block delivered to the output path for this channel.
/// The signalled extension, if present, always belongs to the selected AU.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CoreInput {
    Current,
    /// HBE lookahead starts with silence in the absence of pre-roll.
    StartupSilence,
    /// The previous overlapped core, possibly embedded in the selected AU.
    Delayed(WindowInput),
}

pub struct ChannelEvidence {
    pub core_input: CoreInput,
    /// Entire core element, relative to the selected access unit.
    pub bits: Range<usize>,
    /// Signalled window sequence, shape and scalefactor band layout.
    pub info: IcsInfo,
    /// Actual ramps selected using the preceding transform as well.
    pub windowing: Windowing,
    pub global_gain: u8,
    /// All spectral lines in natural order within each transform.
    pub quantized: Vec<i32>,
    /// Final input to the inverse transform after stereo reconstruction and TNS.
    pub spectrum: Vec<f32>,
    /// Unwindowed samples, concatenated in transform order.
    pub imdct: Vec<f32>,
    /// Full 2N windowed block, including the internal short-window overlaps.
    pub windowed: Vec<f32>,
    /// Incoming N-sample tail. Empty at startup without pre-roll.
    pub overlap: Vec<f32>,
    /// Coded transform owners in the core overlap-add, before any QMF
    /// filtering. These are not output sample ranges when SBR is present.
    /// Earlier predictors, noise and window selectors can also affect a
    /// term. The ranges are not a transitive bit dependency graph.
    pub windows: Vec<WindowSpan>,
}

impl Decoder {
    /// Advance exactly as for [Self::decode_pcm], keeping measurements for
    /// the outer frame only. A failure discards all partial measurements.
    pub fn decode(&mut self, bytes: Bytes) -> Result<DecodedFrame, DecodeError> {
        let mut capture = Capture {
            channels: Vec::with_capacity(self.config.core_channels()),
            sbr: Vec::new(),
            // Without committed state, any measured tail can only come
            // from a child of this very same physical access unit.
            inputs_back: usize::from(self.history.is_some()),
        };
        let pcm = self.decode_inner(bytes, Some(&mut capture))?;
        Ok(DecodedFrame {
            pcm,
            channels: capture.channels,
            sbr: capture.sbr,
        })
    }
}

pub(super) struct Capture {
    pub(super) sbr: Vec<SbrEvidence>,
    channels: Vec<ChannelEvidence>,
    pub(super) inputs_back: usize,
}

impl Capture {
    pub(super) fn record(
        &mut self,
        channel: &Channel<'_>,
        previous: Option<&Overlap>,
        source: ChannelSource<'_>,
        windowing: Windowing,
        imdct: Vec<f32>,
        block: &[f32],
    ) {
        let n = channel.values.len();
        let bits = source.bits;
        let prior_input = |bits: &Range<usize>| WindowInput {
            inputs_back: self.inputs_back,
            bits: bits.clone(),
        };
        let current = WindowInput {
            inputs_back: 0,
            bits: bits.clone(),
        };
        let mut windows = Vec::new();
        let mut start = 0;
        if let Some(prior) = previous {
            // A short right ramp leaves a zero-padded suffix. Attribute
            // only the supported part to the preceding transform. Both
            // forms of LONG_START (including STOP_START) end identically.
            start = Windowing::Standard(prior.info.window_sequence)
                .short_tail_len(n)
                .unwrap_or(n);
            windows.push(WindowSpan {
                samples: 0..start,
                current: vec![current.clone()],
                previous: vec![prior_input(&prior.bits)],
            });
        }
        if start < n {
            windows.push(WindowSpan {
                samples: start..n,
                current: vec![current],
                previous: Vec::new(),
            });
        }
        let core_input = match source.input {
            BankInput::Current => CoreInput::Current,
            BankInput::StartupSilence => CoreInput::StartupSilence,
            BankInput::Delayed { bits, .. } => CoreInput::Delayed(prior_input(bits)),
        };
        self.channels.push(ChannelEvidence {
            core_input,
            bits: bits.clone(),
            info: channel.info,
            windowing,
            global_gain: channel.global_gain,
            quantized: channel
                .quantized
                .iter()
                .flat_map(|w| w.coefficients())
                .collect(),
            spectrum: channel.values.clone(),
            imdct,
            windowed: block.to_vec(),
            overlap: previous.map_or_else(Vec::new, |p| p.tail.clone()),
            windows,
        });
    }
}
