//! Measurements from the same synthesis stages that produce the PCM.
//! Ranges identify whole coded elements. A stereo pair has one shared
//! source even when its two reconstructed spectra differ.
use std::ops::Range;

use bytes::Bytes;

use super::{Channel, DecodeError, Decoder, IcsInfo, Previous, acelp};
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

pub struct ChannelEvidence {
    /// Entire core element, relative to the selected access unit.
    pub bits: Range<usize>,
    pub core: CoreEvidence,
}

/// A predictive channel has no FD spectrum or overlap-add decomposition.
pub enum CoreEvidence {
    Fd(FdEvidence),
    Acelp(AcelpEvidence),
}

/// Input actually used at the first LP boundary, including any FAC.
pub enum AcelpInput {
    /// Half a frame in 16-bit units before the bass post-filter.
    /// At stream start the transform contribution is silent.
    Overlap {
        prior: Option<WindowInput>,
        samples: Vec<f32>,
    },
    /// The previous predictor supplies excitation, synthesis and delay memory.
    Prediction(WindowInput),
}

impl AcelpInput {
    pub fn previous(&self) -> Option<&WindowInput> {
        match self {
            Self::Overlap { prior, .. } => prior.as_ref(),
            Self::Prediction(input) => Some(input),
        }
    }
}

pub struct AcelpEvidence {
    pub input: AcelpInput,
    pub bpf_control_info: bool,
    /// Raw adaptive and fixed codebook sum retained for future prediction.
    pub excitation: Vec<f32>,
    /// Input to LP synthesis after gain smoothing and pitch enhancement.
    pub enhanced: Vec<f32>,
    /// De-emphasized samples before the bass post-filter, in 16-bit units.
    pub synthesis: Vec<f32>,
    /// Delayed and normalized signal supplied to the output or QMF bank.
    pub core_pcm: Vec<f32>,
}

pub struct FdEvidence {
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
    pub input: FdInput,
}

/// Only a pair of transform frames admits an ordinary overlap-add plot.
pub enum FdInput {
    Overlap {
        /// Incoming N-sample tail. Empty at startup without pre-roll.
        samples: Vec<f32>,
        /// Direct owners before any QMF filtering. Noise and prediction
        /// can also depend on earlier inputs.
        windows: Vec<WindowSpan>,
    },
    Acelp {
        prior: WindowInput,
        /// The joined signal after draining the bass post-filter.
        core_pcm: Vec<f32>,
    },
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
    pub(super) fn record_acelp(
        &mut self,
        bits: &Range<usize>,
        bpf_control_info: bool,
        measurements: acelp::Measurements,
        core_pcm: Vec<f32>,
    ) {
        self.channels.push(ChannelEvidence {
            bits: bits.clone(),
            core: CoreEvidence::Acelp(AcelpEvidence {
                input: measurements.input,
                bpf_control_info,
                excitation: measurements.excitation,
                enhanced: measurements.enhanced,
                synthesis: measurements.synthesis,
                core_pcm,
            }),
        });
    }

    pub(super) fn fd_input(
        &self,
        previous: Previous<'_>,
        bits: &Range<usize>,
        block: &[f32],
    ) -> FdInput {
        let n = block.len();
        let prior_input = |bits: &Range<usize>| WindowInput {
            inputs_back: self.inputs_back,
            bits: bits.clone(),
        };
        let previous = match previous {
            Previous::Acelp(s) => {
                return FdInput::Acelp {
                    prior: prior_input(&s.bits),
                    core_pcm: block.to_vec(),
                };
            }
            Previous::Fd(fd) => fd,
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
        FdInput::Overlap {
            samples: previous.map_or_else(Vec::new, |p| p.fd_samples().collect()),
            windows,
        }
    }

    pub(super) fn record_fd(
        &mut self,
        channel: &Channel<'_>,
        input: FdInput,
        bits: &Range<usize>,
        windowing: Windowing,
        imdct: Vec<f32>,
        windowed: Vec<f32>,
    ) {
        self.channels.push(ChannelEvidence {
            bits: bits.clone(),
            core: CoreEvidence::Fd(FdEvidence {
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
                windowed,
                input,
            }),
        });
    }
}
