//! Direct coded inputs to lossless reconstruction. Keep compact logical
//! offsets for a selected frame. Materialize physical fragments on demand.
use std::{fmt, ops::Range, sync::Arc};

use super::{AudioOrigin, AudioRegion};

/// What the selected field contributes before prediction and channel mixing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSampleKind {
    Constant,
    Verbatim,
    WarmUp,
    RiceResidual,
    RawResidual,
    GolombResidual,
    LowBits,
    /// A shared declaration of zero residuals. No individual bits exist.
    ImplicitZero,
}

impl AudioSampleKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Constant => "Constant sample",
            Self::Verbatim => "Verbatim sample",
            Self::WarmUp => "Predictor warm-up",
            Self::RiceResidual => "Rice residual",
            Self::RawResidual => "Raw residual",
            Self::GolombResidual => "Adaptive Golomb residual",
            Self::LowBits => "Uncompressed low bits",
            Self::ImplicitZero => "Shared zero residuals",
        }
    }
}

/// One input field in a region. Both the exclusive sample end and the
/// logical bit offsets are relative to the start of that region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSampleRun {
    pub end_sample: u32,
    pub kind: AudioSampleKind,
    pub bits: Range<u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum AudioSampleCodeError {
    #[error("The coded fields do not cover the region's samples exactly")]
    Samples,
    #[error("Coded sample ranges must be ordered and contained in the region")]
    Bits,
}

#[derive(Clone, PartialEq, Eq)]
pub struct AudioSampleCodes(CodeIndex);

#[derive(Clone, PartialEq, Eq)]
enum CodeIndex {
    Runs(Arc<[AudioSampleRun]>),
    // A verbatim or low-bit plane has fixed geometry. Computing one
    // offset on demand avoids retaining a row per uncompressed value.
    Interleaved {
        kind: AudioSampleKind,
        samples: u32,
        first: u32,
        stride: u32,
        width: u32,
    },
}

impl fmt::Debug for AudioSampleCodes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut view = f.debug_struct("AudioSampleCodes");
        match &self.0 {
            CodeIndex::Runs(rows) => view.field("runs", &rows.len()),
            CodeIndex::Interleaved { samples, .. } => view.field("interleaved_samples", samples),
        }
        .finish()
    }
}

impl AudioSampleCodes {
    pub fn try_new(
        runs: Vec<AudioSampleRun>,
        samples: usize,
        sources: &[AudioOrigin],
    ) -> Result<Self, AudioSampleCodeError> {
        let extent = Self::extent(sources).ok_or(AudioSampleCodeError::Bits)?;
        let mut sample = 0;
        let mut bit = 0;
        for run in &runs {
            if run.end_sample <= sample
                || (run.end_sample - sample != 1
                    && !matches!(
                        run.kind,
                        AudioSampleKind::Constant | AudioSampleKind::ImplicitZero
                    ))
            {
                return Err(AudioSampleCodeError::Samples);
            }
            if run.bits.is_empty() || run.bits.start < bit || u64::from(run.bits.end) > extent {
                return Err(AudioSampleCodeError::Bits);
            }
            sample = run.end_sample;
            bit = run.bits.end;
        }
        if sample == 0 || sample as usize != samples {
            return Err(AudioSampleCodeError::Samples);
        }
        Ok(Self(CodeIndex::Runs(runs.into())))
    }

    /// Select a single lane from a tightly interleaved bit plane.
    /// Sources cover all lanes in transmission order, even across fragments.
    pub fn try_interleaved(
        kind: AudioSampleKind,
        samples: u32,
        lanes: u8,
        lane: u8,
        width: u8,
        sources: &[AudioOrigin],
    ) -> Result<Self, AudioSampleCodeError> {
        if samples == 0
            || lane >= lanes
            || !matches!(kind, AudioSampleKind::Verbatim | AudioSampleKind::LowBits)
        {
            return Err(AudioSampleCodeError::Samples);
        }
        let width = u32::from(width);
        let stride = width * u32::from(lanes);
        let extent = stride
            .checked_mul(samples)
            .ok_or(AudioSampleCodeError::Bits)?;
        if width == 0 || Self::extent(sources) != Some(u64::from(extent)) {
            return Err(AudioSampleCodeError::Bits);
        }
        Ok(Self(CodeIndex::Interleaved {
            kind,
            samples,
            first: u32::from(lane) * width,
            stride,
            width,
        }))
    }

    fn extent(sources: &[AudioOrigin]) -> Option<u64> {
        sources.iter().try_fold(0u64, |n, source| {
            let len = source.bits.end.checked_sub(source.bits.start)?;
            n.checked_add(len).filter(|_| len != 0)
        })
    }

    // Runs are immutable and ordered, but their containing region can change.
    // Check the full extent even when only an early sample is being requested.
    pub(super) fn valid_for(&self, region: &AudioRegion) -> bool {
        let extent = Self::extent(&region.sources);
        match &self.0 {
            CodeIndex::Runs(rows) => rows.last().is_some_and(|last| {
                last.end_sample as usize == region.samples.len()
                    && extent.is_some_and(|n| u64::from(last.bits.end) <= n)
            }),
            CodeIndex::Interleaved {
                samples, stride, ..
            } => {
                *samples as usize == region.samples.len()
                    && extent == Some(u64::from(stride * samples))
            }
        }
    }

    pub(super) fn at(&self, region: &AudioRegion, index: usize) -> Option<AudioSampleCode> {
        let local = index.checked_sub(region.samples.start)?;
        let (first, run) = match &self.0 {
            CodeIndex::Runs(rows) => {
                let row = rows.partition_point(|run| run.end_sample as usize <= local);
                let first = rows.get(..row)?.last().map_or(0, |r| r.end_sample as usize);
                (first, rows.get(row)?.clone())
            }
            CodeIndex::Interleaved {
                kind,
                samples,
                first,
                stride,
                width,
            } => {
                if local >= *samples as usize {
                    return None;
                }
                let start = first + stride * local as u32;
                (
                    local,
                    AudioSampleRun {
                        end_sample: local as u32 + 1,
                        kind: *kind,
                        bits: start..start + width,
                    },
                )
            }
        };
        let sources = AudioOrigin::project(
            region.sources.iter().cloned(),
            u64::from(run.bits.start)..u64::from(run.bits.end),
        )?;
        Some(AudioSampleCode {
            kind: run.kind,
            samples: region.samples.start + first..region.samples.start + run.end_sample as usize,
            sources: sources.into(),
        })
    }
}

/// One field selected for a measured sample. The access-unit sample range
/// may include other samples that use exactly the same declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSampleCode {
    pub kind: AudioSampleKind,
    pub samples: Range<usize>,
    pub sources: Arc<[AudioOrigin]>,
}

impl AudioSampleCode {
    pub fn label(&self) -> String {
        format!(
            "{} · {}..{}",
            self.kind.label(),
            self.samples.start,
            self.samples.end
        )
    }
}
