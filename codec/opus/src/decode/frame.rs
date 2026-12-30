//! Opus frame composition and mode transitions (RFC 6716 §4.5).
use std::{f32::consts::FRAC_PI_2, ops::Range};

use wire_codec::{ArithmeticTrace, WireSchema};

use super::{
    CeltTrace, DecodeError, SilkTrace, celt::CeltDecoder, range::RangeDecoder, silk::SilkDecoder,
};
use crate::toc::{OpusBandwidth, OpusFrameDuration, OpusMode, OpusToc, OpusTocConfig};

#[derive(WireSchema)]
#[wire(
    doc = "Opus SILK/Hybrid/CELT mode-transition redundancy signaling and embedded 5 ms CELT frame.",
    spec = media_standards::RFC6716,
    syntax = "4.5",
    semantics = "4.5"
)]
#[wire_scope(
    transition,
    doc = "Mode-switching redundancy control symbols following the SILK layer.",
    syntax = "4.5",
    semantics = "4.5"
)]
#[wire_scope(
    redundant_celt,
    doc = "Independently range-coded 5 ms CELT transition frame split from the tail of the main frame.",
    note = "Crossfaded at the beginning or end of the frame using the squared CELT MDCT window.",
    syntax = "4.5",
    semantics = "4.5"
)]
#[wire_transient(
    redundancy_flag,
    domain = Flag,
    doc = "Flag indicating whether a redundant 5 ms CELT transition frame is embedded.",
    note = "Coded with logp=12 in Hybrid mode when >= 37 bits remain; implicit in SILK-only mode when >= 17 bits remain.",
    syntax = "4.5",
    semantics = "4.5"
)]
#[wire_transient(
    redundancy_position,
    values = TransitionPosition,
    doc = "1-bit position of the 5 ms redundant CELT frame (1 = beginning of frame, 0 = end of frame).",
    syntax = "4.5",
    semantics = "4.5"
)]
#[wire_transient(
    redundancy_size_minus_2,
    domain = Numeric,
    unit = "bytes",
    doc = "Hybrid-mode uniform uint(256) coding the redundant CELT payload length minus 2 bytes.",
    note = "Actual redundant CELT size is redundancy_size_minus_2 + 2 (2..=257 bytes); must not overlap the decoded SILK frame.",
    syntax = "4.5",
    constraint = "4.5"
)]
struct Switch;

#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "opus.redundancy_position", spec = media_standards::RFC6716, clause = "4.5")]
pub enum TransitionPosition {
    /// Redundant CELT audio covers the first 5 ms.
    #[inspect(value = 1)]
    Beginning,
    /// Redundant CELT audio covers the last 5 ms.
    #[inspect(value = 0)]
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entropy {
    pub bytes: usize,
    pub symbols: u32,
    pub raw_bits: u32,
    /// Total entropy cost in eighths of a bit, including raw bits.
    pub bits_q3: u32,
    pub range: u32,
}

impl From<&RangeDecoder<'_>> for Entropy {
    fn from(rd: &RangeDecoder<'_>) -> Self {
        Self {
            bytes: rd.storage(),
            symbols: rd.symbols(),
            raw_bits: rd.raw_bits(),
            bits_q3: rd.tell_frac(),
            range: rd.range(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Transition {
    pub position: TransitionPosition,
    pub entropy: Entropy,
    pub celt: CeltTrace,
}

#[derive(Debug, PartialEq)]
pub struct FrameEvidence {
    pub stream: usize,
    pub toc_offset: usize,
    pub index: usize,
    /// Access-unit relative. Includes any independently coded transition.
    pub bytes: Range<usize>,
    /// Per-channel 48 kHz time in the access unit.
    pub samples: Range<usize>,
    pub toc: OpusToc,
    pub output_channels: usize,
    pub entropy: Entropy,
    pub silk: Option<SilkTrace>,
    pub celt: Option<CeltTrace>,
    pub transition: Option<Transition>,
    pub final_range: u32,
}

pub(super) struct Frame {
    pub pcm: Vec<f32>,
    pub entropy: Entropy,
    pub silk: Option<SilkTrace>,
    pub celt: Option<CeltTrace>,
    pub transition: Option<Transition>,
    pub final_range: u32,
}

#[derive(Clone, Default)]
pub(super) struct Stream {
    silk: SilkDecoder,
    celt: CeltDecoder,
    previous: Option<OpusMode>,
    trailing_redundancy: bool,
}

struct Redundancy<'a> {
    position: TransitionPosition,
    coder: RangeDecoder<'a>,
}

fn redundancy<'a>(
    rd: &mut RangeDecoder<'a>,
    mode: OpusMode,
) -> Result<Option<Redundancy<'a>>, DecodeError> {
    let remaining = (rd.storage() as u32 * 8).saturating_sub(rd.tell());
    rd.group(Switch::F.transition, 0);
    rd.field(Switch::F.redundancy_flag);
    let present = match mode {
        OpusMode::Hybrid => remaining >= 37 && rd.bit_logp(12)?,
        OpusMode::SilkOnly => remaining >= 17,
        OpusMode::CeltOnly => false,
    };
    if !present {
        return Ok(None);
    }
    rd.field(Switch::F.redundancy_position);
    let position = if rd.bit_logp(1)? {
        TransitionPosition::Beginning
    } else {
        TransitionPosition::End
    };
    let size = if mode == OpusMode::Hybrid {
        rd.field(Switch::F.redundancy_size_minus_2);
        2 + rd.uint(256)? as usize
    } else {
        rd.storage() - rd.tell().div_ceil(8) as usize
    };
    let coder = RangeDecoder::new(rd.remove_suffix(size)?);
    Ok(Some(Redundancy { position, coder }))
}

fn celt_config(
    config: OpusTocConfig,
    duration: OpusFrameDuration,
) -> Result<OpusTocConfig, DecodeError> {
    let bandwidth = match config.bandwidth() {
        OpusBandwidth::Mediumband => OpusBandwidth::Wideband,
        other => other,
    };
    Ok(OpusTocConfig::from_parameters(
        OpusMode::CeltOnly,
        bandwidth,
        duration,
    )?)
}

impl Stream {
    pub(super) fn decode(
        &mut self,
        bytes: &[u8],
        config: OpusTocConfig,
        coded: usize,
        channels: usize,
        evidence: bool,
        trace: Option<&mut ArithmeticTrace>,
    ) -> Result<Frame, DecodeError> {
        if bytes.len() <= 1 {
            // RFC 6716 §3.2.1 permits missing data. Its timing survives in
            // the framing layer. An inspector cannot measure concealed PCM.
            return Err(DecodeError::NoAudio);
        }
        let mode = config.mode();
        let mut rd = RangeDecoder::new(bytes);
        if trace.is_some() {
            rd.trace();
        }
        let mut redundant = None;
        let result = (|| {
            let mut silk = None;
            let mut celt = None;
            let mut pcm = Vec::new();
            if mode != OpusMode::CeltOnly {
                if self.previous == Some(OpusMode::CeltOnly) {
                    self.silk = SilkDecoder::default();
                }
                let (low, info) = self
                    .silk
                    .decode_to(&mut rd, config, coded, channels, evidence)?;
                pcm = low;
                silk = info;
                redundant = redundancy(&mut rd, mode)?;
            }

            // The leading redundant frame uses the *old* CELT state. The
            // trailing one primes the following packet with a new state.
            let mut extra = None;
            if let Some(r) = &mut redundant {
                if trace.is_some() {
                    r.coder.trace();
                }
                if r.position == TransitionPosition::Beginning {
                    extra = Some(self.celt.decode_to(
                        &mut r.coder,
                        celt_config(config, OpusFrameDuration::Ms5)?,
                        coded,
                        channels,
                        evidence,
                    )?);
                }
            }

            if mode != OpusMode::SilkOnly {
                // Figure 18 also hands a trailing CELT overlap to Hybrid
                // after narrow/medium-band SILK. Reset only the LP history.
                if self.previous != Some(mode) && !self.trailing_redundancy {
                    self.celt = CeltDecoder::default();
                }
                let (high, info) = self
                    .celt
                    .decode_to(&mut rd, config, coded, channels, evidence)?;
                celt = info;
                if mode == OpusMode::Hybrid {
                    add(&mut pcm, &high);
                } else {
                    pcm = high;
                }
            } else if self.previous == Some(OpusMode::Hybrid) && !self.trailing_redundancy {
                // Flush the previous high-band overlap across the first 2.5 ms.
                let (overlap, _) = self.celt.decode_to(
                    &mut RangeDecoder::new(&[0xff, 0xff]),
                    celt_config(config, OpusFrameDuration::Ms2_5)?,
                    coded,
                    channels,
                    false,
                )?;
                add(&mut pcm, &overlap);
            }

            let mut final_range = rd.range();
            let mut transition = None;
            self.trailing_redundancy = false;
            if let Some(r) = &mut redundant {
                if r.position == TransitionPosition::End {
                    self.celt = CeltDecoder::default();
                    extra = Some(self.celt.decode_to(
                        &mut r.coder,
                        celt_config(config, OpusFrameDuration::Ms5)?,
                        coded,
                        channels,
                        evidence,
                    )?);
                    self.trailing_redundancy = true;
                }
                let (audio, info) = extra.ok_or(DecodeError::Invalid("missing transition"))?;
                mix(&mut pcm, &audio, channels, r.position);
                final_range ^= r.coder.range();
                transition = info.map(|celt| Transition {
                    position: r.position,
                    entropy: Entropy::from(&r.coder),
                    celt,
                });
            }
            self.previous = Some(mode);
            Ok(Frame {
                pcm,
                silk,
                celt,
                entropy: Entropy::from(&rd),
                transition,
                final_range,
            })
        })();
        if let Some(trace) = trace {
            rd.finish(trace, 0, result.is_ok());
            if let Some(r) = &mut redundant {
                let section = trace.enter(Switch::F.redundant_celt, None);
                r.coder.finish(trace, rd.storage() * 8, result.is_ok());
                trace.exit(section);
            }
        }
        result
    }
}

fn add(pcm: &mut [f32], extra: &[f32]) {
    for (sample, high) in pcm.iter_mut().zip(extra) {
        *sample += high;
    }
}

/// The crossfade window is the square of the CELT MDCT window.
fn mix(pcm: &mut [f32], extra: &[f32], channels: usize, position: TransitionPosition) {
    let hop = 120 * channels;
    let destination = match position {
        TransitionPosition::Beginning => {
            pcm[..hop].copy_from_slice(&extra[..hop]);
            &mut pcm[hop..2 * hop]
        }
        TransitionPosition::End => {
            let start = pcm.len() - hop;
            &mut pcm[start..]
        }
    };
    for (i, (out, incoming)) in destination
        .chunks_exact_mut(channels)
        .zip(extra[hop..].chunks_exact(channels))
        .enumerate()
    {
        let phase = FRAC_PI_2 * (i as f32 + 0.5) / 120.;
        let mut weight = (FRAC_PI_2 * phase.sin().powi(2)).sin().powi(2);
        if position == TransitionPosition::Beginning {
            weight = 1. - weight;
        }
        for (sample, &value) in out.iter_mut().zip(incoming) {
            *sample += weight * (value - *sample);
        }
    }
}
