//! Measurements from the same synthesis stages that produce the PCM.
//! Ranges identify whole coded elements. A stereo pair has one shared
//! source even when its two reconstructed spectra differ.
use std::ops::Range;

use crate::mpeg4_configuration::usac_specific_config::Mps212Config;
use bytes::Bytes;

use super::{
    Channel, DecodeError, Decoder, IcsInfo, Previous, SynthesisWindow, TransformShape, lpd,
};
use crate::decode::{SbrEvidence, WindowInput, WindowSpan, filterbank::Windowing};

/// One outer access unit. Embedded pre-roll never emits a second frame.
pub struct DecodedFrame {
    /// Interleaved in configured element order, with no presentation edits.
    pub pcm: Vec<f32>,
    /// One entry per coded channel. A spatial downmix can feed two outputs.
    pub channels: Vec<ChannelEvidence>,
    /// Transmitted SBR data in output order. Use `SbrEvidence::channel`
    /// for the first output index. LFE and unsampled residuals carry no SBR.
    pub sbr: Vec<SbrEvidence>,
    /// One entry per spatial element, in element order.
    pub spatial: Vec<SpatialEvidence>,
    /// Final output transition. Core and QMF measurements precede it.
    pub fade_in: Option<FadeIn>,
}

/// Routes actually used by 2-1-2 synthesis. A residual configuration
/// can consume two cores but use the downmix alone at zero residual bands.
pub struct SpatialEvidence {
    pub first_core: usize,
    pub first_output: usize,
    pub config: Mps212Config,
    /// Range of the current spatial parameters in the outer AU.
    pub bits: Range<usize>,
    /// Previous matrix and filter state, including embedded pre-roll.
    pub previous: Option<WindowInput>,
    pub sets: usize,
}

/// Startup gain applied on the output clock, after channel interleaving.
pub struct FadeIn {
    /// Offset of applyCrossfade in the outer access unit.
    pub flag_bit: usize,
    /// Interleaved prefix before fading, in the same units as the PCM.
    pub input: Vec<f32>,
}

pub struct ChannelEvidence {
    /// Entire core element, relative to the selected access unit.
    pub bits: Range<usize>,
    pub core: CoreEvidence,
}

/// LPD transform boundaries are independent of the FD window sequence.
pub enum CoreEvidence {
    Fd(FdEvidence),
    Lpd(LpdEvidence),
}

/// Input actually used at the first LP boundary, including any FAC.
pub enum LpdInput {
    /// Half a frame in 16-bit units before the bass post-filter.
    /// At stream start the transform contribution is silent.
    Overlap {
        prior: Option<WindowInput>,
        samples: Vec<f32>,
    },
    /// The previous LPD core supplies its terminal prediction and pending signal.
    Prediction(WindowInput),
}

impl LpdInput {
    pub fn previous(&self) -> Option<&WindowInput> {
        match self {
            Self::Overlap { prior, .. } => prior.as_ref(),
            Self::Prediction(input) => Some(input),
        }
    }
}

pub struct LpdEvidence {
    pub input: LpdInput,
    pub bpf_control_info: bool,
    /// One entry per actual block, regardless of its duration.
    pub blocks: Vec<LpdBlockEvidence>,
    /// Current superframe before the delay and any post-filter. The
    /// outgoing transform flank remains unfolded until its successor.
    pub synthesis: Vec<f32>,
    /// Delayed and normalized signal supplied to the output or QMF bank.
    pub core_pcm: Vec<f32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LpdKind {
    Acelp,
    Tcx,
}

pub enum LpdBlockEvidence {
    Acelp {
        /// Raw adaptive and fixed codebook sum retained for future prediction.
        excitation: Vec<f32>,
        /// Input to LP synthesis after gain smoothing and pitch enhancement.
        enhanced: Vec<f32>,
    },
    Tcx {
        /// Shaped spectral lines in natural order, before the transform gain.
        spectrum: Vec<f32>,
        gain: f64,
    },
}

impl LpdBlockEvidence {
    pub fn kind(&self) -> LpdKind {
        match self {
            Self::Acelp { .. } => LpdKind::Acelp,
            Self::Tcx { .. } => LpdKind::Tcx,
        }
    }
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

/// Previous FD contribution after matching the two slopes.
pub struct FdOverlap {
    /// Shape used on both sides of this overlap.
    pub left_shape: TransformShape,
    /// Incoming N-sample tail, including any trailing zero padding.
    pub samples: Vec<f32>,
}

/// Only a pair of transform frames admits an ordinary overlap-add plot.
pub enum FdInput {
    Overlap {
        /// Absent at startup without a pre-roll predecessor.
        prior: Option<FdOverlap>,
        /// Direct owners before any QMF filtering. Noise and prediction
        /// can also depend on earlier inputs.
        windows: Vec<WindowSpan>,
    },
    Lpd {
        last: LpdKind,
        prior: WindowInput,
        /// The joined signal, including any remaining bass post-filter delay.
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
            spatial: Vec::new(),
            fade_in: None,
            // Without committed state, any measured tail can only come
            // from a child of this very same physical access unit.
            inputs_back: usize::from(self.history.is_some()),
        };
        let pcm = self.decode_inner(bytes, Some(&mut capture))?;
        Ok(DecodedFrame {
            pcm,
            channels: capture.channels,
            sbr: capture.sbr,
            spatial: capture.spatial,
            fade_in: capture.fade_in,
        })
    }
}

pub(super) struct Capture {
    pub(super) sbr: Vec<SbrEvidence>,
    pub(super) spatial: Vec<SpatialEvidence>,
    pub(super) fade_in: Option<FadeIn>,
    channels: Vec<ChannelEvidence>,
    pub(super) inputs_back: usize,
}

impl Capture {
    pub(super) fn record_lpd(
        &mut self,
        bits: &Range<usize>,
        bpf_control_info: bool,
        measurements: lpd::Measurements,
        core_pcm: Vec<f32>,
    ) {
        self.channels.push(ChannelEvidence {
            bits: bits.clone(),
            core: CoreEvidence::Lpd(LpdEvidence {
                input: measurements.input,
                bpf_control_info,
                blocks: measurements.blocks,
                synthesis: measurements.synthesis,
                core_pcm,
            }),
        });
    }

    pub(super) fn fd_input(
        &self,
        previous: Previous<'_>,
        window: SynthesisWindow,
        bits: &Range<usize>,
        block: &[f32],
    ) -> FdInput {
        let n = block.len();
        let prior_input = |bits: &Range<usize>| WindowInput {
            inputs_back: self.inputs_back,
            bits: bits.clone(),
        };
        let previous = match previous {
            Previous::Lpd(s) => {
                return FdInput::Lpd {
                    last: s.kind(),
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
            // Attribute only the non-padded support of the actual join.
            start = window.sequence.left_slope().support(n);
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
            prior: previous.map(|p| FdOverlap {
                left_shape: window.left_shape,
                samples: window.prior_samples(p).collect(),
            }),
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
