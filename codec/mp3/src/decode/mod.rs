//! Stateful MPEG Audio Layer III decoding (ISO/IEC 11172-3 §2.4.3.4,
//! ISO/IEC 13818-3 §2.4.3.2, plus the MPEG-2.5 low-rate extension).
//!
//! The input is a checked physical [`Mp3Frame`]. The bit reservoir, hybrid
//! overlap and synthesis delay lines belong to one decoder and one stream.
//! Presentation trimming and source offsets belong to the caller.

mod bands;
mod huffman;
mod main_data;
mod reservoir;
mod synthesis;
mod tables;

use std::ops::Range;

use bytes::Bytes;
use thiserror::Error;
use wire_codec::{ByteReader, SyntaxTree, WireCodecError, WireInspectWith};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{GranuleChannel, Mp3Config, Mp3Frame};
use main_data::MainData;
use reservoir::Reservoir;
pub use synthesis::GranuleWindow;
use synthesis::Synthesis;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("Layer III main data: {0}")]
    Wire(#[from] WireCodecError),
    #[error("Layer III frame integrity: {0}")]
    Integrity(#[from] crate::Mp3Error),
    #[error(
        "Layer III needs {required} previous main-data bytes but only {available} are available"
    )]
    MissingReservoir { required: usize, available: usize },
    #[error("Layer III configuration changed from {previous:?} to {current:?} without reset")]
    ConfigurationChanged {
        previous: Mp3Config,
        current: Mp3Config,
    },
    #[error("inconsistent Layer III frame or side information")]
    InvalidFrame,
    #[error("reserved Layer III Huffman table {table} at main-data bit {bit}")]
    InvalidTable { table: u8, bit: usize },
    #[error("Layer III field at main-data bit {bit} needs {width} bits, channel ends at bit {end}")]
    ChannelOverrun {
        bit: usize,
        width: usize,
        end: usize,
    },
    #[error("inconsistent Layer III stereo windows at granule {granule}")]
    StereoWindows { granule: u8 },
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Integrity(ref e) => return e.diagnostic(),
            Self::MissingReservoir {
                required,
                available,
            } => reason!("mp3.reservoir", required, available),
            Self::ConfigurationChanged { .. } => reason!("mp3.config_change"),
            Self::InvalidFrame => reason!("mp3.inconsistent_frame"),
            Self::InvalidTable { table, bit } => reason!("mp3.huffman_table", table, bit),
            Self::ChannelOverrun { bit, width, end } => {
                reason!("mp3.channel_overrun", bit, width, end)
            }
            Self::StereoWindows { granule } => reason!("mp3.stereo_windows", granule),
        })
    }
}

/// A piece of the logical main-data input. Both ranges are half-open byte
/// offsets. The source range starts at the *physical frame header*, not at
/// the beginning of its data area. The last byte can be only partly used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSegment {
    /// Zero denotes the current frame, one the preceding physical frame.
    pub frames_back: usize,
    pub frame_bytes: Range<usize>,
    pub main_data_bytes: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BandEvidence {
    pub band: u8,
    /// None for long windows, 0..=2 for each short window.
    pub window: Option<u8>,
    /// Range in the 576 Huffman lines, before short-window reordering.
    pub lines: Range<usize>,
    pub scalefactor: u8,
    /// Transmitted bits in main_data, including the original granule for
    /// MPEG-1 scfsi reuse. Empty for implicit values.
    pub scalefactor_bits: Range<usize>,
    /// Amplitude multiplier applied during requantization, before stereo.
    pub gain: f32,
    /// Sum of squares of reconstructed lines after stereo, before antialias.
    pub energy: f32,
    pub intensity: bool,
    pub mid_side: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelEvidence {
    pub granule: u8,
    pub channel: u8,
    pub info: GranuleChannel,
    /// Physical frame-relative side information, including zero-length channels.
    pub side_info_bits: Range<usize>,
    pub part2_bits: u16,
    /// Includes escape and sign bits, excludes stuffing.
    pub huffman_bits: u16,
    pub stuffing_bits: u16,
    pub nonzero_lines: u16,
    /// Half-open bit range in [`DecodedFrame::main_data`].
    pub main_data_bits: Range<usize>,
    pub bands: Vec<BandEvidence>,
}

impl ChannelEvidence {
    /// Contiguous runs of scalefactors copied from granule zero. Do not
    /// include skipped partitions or the earlier granule's Huffman data.
    pub fn reused_scalefactor_bits(&self) -> Vec<Range<usize>> {
        let mut runs: Vec<Range<usize>> = Vec::new();
        if self.granule == 0 {
            return runs;
        }
        for band in &self.bands {
            let bits = &band.scalefactor_bits;
            if bits.is_empty() || bits.end > self.main_data_bits.start {
                continue;
            }
            if let Some(last) = runs.last_mut()
                && last.end == bits.start
            {
                last.end = bits.end;
            } else {
                runs.push(bits.clone());
            }
        }
        runs
    }
}

#[derive(Debug)]
pub struct DecodedFrame {
    /// Untrimmed, interleaved floating point PCM at the input sampling rate.
    pub pcm: Vec<f32>,
    /// Granule first, then channel.
    pub channels: Vec<ChannelEvidence>,
    pub sources: Vec<SourceSegment>,
    pub main_data: Bytes,
    /// Same coordinate space as `main_data`, including any last-byte tail.
    pub tree: Option<SyntaxTree>,
}

#[derive(Default, Clone)]
pub struct Decoder {
    config: Option<Mp3Config>,
    reservoir: Reservoir,
    synthesis: [Synthesis; 2],
}

enum Capture<'a> {
    Pcm,
    Syntax,
    Windows(&'a mut Vec<GranuleWindow>),
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new stream or discard all state at a discontinuity.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Append an earlier frame's physical main data in decode order. This
    /// does not follow its back-pointer or produce any synthesis history.
    /// After seeking, prime enough bytes for the first warm-up frame, then
    /// decode at least two full granules before the target if available.
    pub fn prime(&mut self, frame: &Mp3Frame) -> Result<(), DecodeError> {
        self.check(frame)?;
        self.reservoir.prime(frame);
        self.config = Some(frame.config());
        Ok(())
    }

    pub fn decode(&mut self, frame: &Mp3Frame) -> Result<DecodedFrame, DecodeError> {
        self.run(frame, Capture::Pcm)
    }

    /// Decode with a Wire Inspect trace of the reassembled main data.
    pub fn decode_inspected(&mut self, frame: &Mp3Frame) -> Result<DecodedFrame, DecodeError> {
        self.run(frame, Capture::Syntax)
    }

    /// Measure each granule in the order of DecodedFrame::channels. The
    /// signal and history terms share playback's inverse transforms and
    /// filter bank, but only the normal decode advances the stream state.
    pub fn decode_measured(
        &mut self,
        frame: &Mp3Frame,
    ) -> Result<(DecodedFrame, Vec<GranuleWindow>), DecodeError> {
        let mut windows = Vec::new();
        let output = self.run(frame, Capture::Windows(&mut windows))?;
        Ok((output, windows))
    }

    fn check(&self, frame: &Mp3Frame) -> Result<(), DecodeError> {
        let current = frame.config();
        if let Some(previous) = self.config
            && previous != current
        {
            return Err(DecodeError::ConfigurationChanged { previous, current });
        }
        frame.validate_crc()?;
        // The frame payload and side information are public. Recheck sizes before
        // using side information as an index or a buffer reservation.
        if frame.crc.is_some() == frame.header.protection_absent
            || frame.main_data_and_ancillary.len()
                != frame.frame_len() - frame.header.main_data_offset()
        {
            return Err(DecodeError::InvalidFrame);
        }
        Ok(())
    }

    fn run(
        &mut self,
        frame: &Mp3Frame,
        mut capture: Capture<'_>,
    ) -> Result<DecodedFrame, DecodeError> {
        self.check(frame)?;
        let (main_data, sources) = self.reservoir.gather(frame)?;
        let (mut data, tree) = if matches!(capture, Capture::Syntax) {
            let report = MainData::inspect_bytes_with(main_data.clone(), frame);
            (report.parsed?, Some(report.tree))
        } else {
            let mut c = ByteReader::from_bytes(main_data.clone());
            (MainData::decode_wire_with(&mut c, frame)?, None)
        };
        // Finish every fallible operation before advancing any history.
        let channels = usize::from(frame.config().channels());
        let mut pcm = vec![0.0; channels * frame.config().samples_per_frame() as usize];
        for (channel, spectral) in data.channels.iter().zip(&mut data.spectral) {
            let first = usize::from(channel.granule) * channels * GranuleWindow::SAMPLES
                + usize::from(channel.channel);
            let state = &mut self.synthesis[usize::from(channel.channel)];
            if let Capture::Windows(windows) = &mut capture {
                windows.push(state.measure(spectral, channel.info.window));
            }
            state.render(spectral, channel.info.window, |i, value| {
                pcm[first + i * channels] = value as f32;
            });
        }
        self.reservoir.commit(frame, main_data.len());
        self.config = Some(frame.config());
        Ok(DecodedFrame {
            pcm,
            channels: data.channels,
            sources,
            main_data,
            tree,
        })
    }
}

#[cfg(test)]
mod tests;
