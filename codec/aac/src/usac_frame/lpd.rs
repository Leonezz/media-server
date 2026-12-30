//! ISO/IEC 23003-3 Tables 35, 40, 41 and 94. A superframe has four
//! divisions. Medium and long TCX blocks span multiple divisions.
mod gain;
mod innovation;
mod lpc;
mod lsf;
mod pitch;
use super::{
    AACCodecError, AACCodecResult, AvqIndex, CoreMode, FacData, SpectralWindow, UsacConfig,
    history::Previous,
    spectral::{CarriedModel, Geometry, Model},
};
use crate::mpeg4_configuration::usac_specific_config::FrameLength;
pub use gain::{AcelpGainIndex, AcelpInnovation, AcelpMeanEnergy};
use innovation::Layout;
pub use innovation::{AcelpIndex, AcelpPulse};
pub use lpc::{LpcData, LpcFilter, LpcMode, LpcSet};
pub use lsf::{LineSpectrum, LpCoefficients, LpcBoundary, LpcSpectra};
use pitch::PitchBook;
pub use pitch::{PitchIndex, PitchLag};
use std::borrow::Cow;
use wire_codec::{BitCursor, InspectLabel, MsbBitCursor, SyntaxValue, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.usac.acelp_core_mode", spec = media_standards::ISO_23003_3_2020, clause = "Table 40")]
#[repr(u8)]
pub enum AcelpCoreMode {
    #[inspect(label = "20-bit fixed codebook")]
    Bits20 = 0,
    #[inspect(label = "28-bit fixed codebook")]
    Bits28 = 1,
    #[inspect(label = "36-bit fixed codebook")]
    Bits36 = 2,
    #[inspect(label = "44-bit fixed codebook")]
    Bits44 = 3,
    #[inspect(label = "52-bit fixed codebook")]
    Bits52 = 4,
    #[inspect(label = "64-bit fixed codebook")]
    Bits64 = 5,
    #[inspect(label = "12-bit fixed codebook")]
    Bits12 = 6,
    #[inspect(label = "16-bit fixed codebook")]
    Bits16 = 7,
}

impl TryFrom<u8> for AcelpCoreMode {
    type Error = AACCodecError;
    fn try_from(bits: u8) -> AACCodecResult<Self> {
        match bits {
            0 => Ok(Self::Bits20),
            1 => Ok(Self::Bits28),
            2 => Ok(Self::Bits36),
            3 => Ok(Self::Bits44),
            4 => Ok(Self::Bits52),
            5 => Ok(Self::Bits64),
            6 => Ok(Self::Bits12),
            7 => Ok(Self::Bits16),
            _ => Err(AACCodecError::InvalidSyntax(
                "USAC ACELP mode exceeds three bits",
            )),
        }
    }
}

impl From<AcelpCoreMode> for u8 {
    fn from(mode: AcelpCoreMode) -> Self {
        mode as u8
    }
}

impl AcelpCoreMode {
    pub const fn fixed_codebook_bits(self) -> u32 {
        match self {
            Self::Bits20 => 20,
            Self::Bits28 => 28,
            Self::Bits36 => 36,
            Self::Bits44 => 44,
            Self::Bits52 => 52,
            Self::Bits64 => 64,
            Self::Bits12 => 12,
            Self::Bits16 => 16,
        }
    }
}

/// Coding used at a given quarter of the superframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Division {
    Acelp,
    TcxShort,
    TcxMedium,
    TcxLong,
}

impl Division {
    /// Number of consecutive quarter-frame slots occupied by one block.
    pub(crate) const fn span(self) -> usize {
        match self {
            Self::Acelp | Self::TcxShort => 1,
            Self::TcxMedium => 2,
            Self::TcxLong => 4,
        }
    }
}

/// One Table 94 code. Its low bits have different meanings depending
/// on the durations of the transform-coded blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LpdMode(u8);

impl LpdMode {
    const MEDIUM_FIRST: u8 = 16;
    const MEDIUM_LAST: u8 = 20;
    const TWO_MEDIUM: u8 = 24;
    const LONG: u8 = 25;

    pub fn divisions(self) -> [Division; 4] {
        use Division::{Acelp, TcxLong, TcxMedium, TcxShort};
        let short = |shift: u32| {
            if self.0 & (1u8 << shift) == 0 {
                Acelp
            } else {
                TcxShort
            }
        };
        match self.0 {
            Self::LONG => [TcxLong; 4],
            Self::TWO_MEDIUM => [TcxMedium; 4],
            Self::MEDIUM_LAST.. => [short(0), short(1), TcxMedium, TcxMedium],
            Self::MEDIUM_FIRST.. => [TcxMedium, TcxMedium, short(0), short(1)],
            _ => [short(0), short(1), short(2), short(3)],
        }
    }
}

impl TryFrom<u8> for LpdMode {
    type Error = AACCodecError;
    fn try_from(code: u8) -> AACCodecResult<Self> {
        if code > Self::LONG {
            return Err(AACCodecError::InvalidSyntax("reserved USAC LPD mode"));
        }
        Ok(Self(code))
    }
}

impl From<LpdMode> for u8 {
    fn from(mode: LpdMode) -> Self {
        mode.0
    }
}

impl InspectLabel for LpdMode {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        let labels = self.divisions().map(|mode| match mode {
            Division::Acelp => "ACELP",
            Division::TcxShort => "TCX short",
            Division::TcxMedium => "TCX medium",
            Division::TcxLong => "TCX long",
        });
        Some(Cow::Owned(labels.join(" / ")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 35", semantics = "6.2.10.2")]
#[wire_scope(acelp_coding, doc = "ACELP division in coding order.")]
#[wire_scope(tcx_coding, doc = "TCX transform indexed by its first division.")]
#[wire_scope(fac_data, doc = "Transition vectors before this division.")]
#[wire_scope(lpc_data, doc = "Filter parameters for this superframe.")]
#[wire_scope(fd_transition, doc = "Transition from the preceding FD channel.")]
pub struct LpdPrefix {
    /// Fixed codebook allocation for every ACELP subframe.
    #[wire(values = AcelpCoreMode, reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.5.2.1", role = constraint))]
    pub acelp_core_mode: AcelpCoreMode,
    /// Coding modes of the four divisions of this superframe.
    #[wire(reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 94", role = constraint))]
    pub lpd_mode: LpdMode,
    /// Bass post-filter control.
    pub bpf_control_info: bool,
    /// Previous mode as signalled, not inferred from decoder history.
    #[wire(values = CoreMode, reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.5.2.1",role=constraint))]
    pub core_mode_last: CoreMode,
    /// Forward aliasing cancellation at the frame transition.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.5.2.1", role = constraint))]
    pub fac_data_present: bool,
    /// One record per ACELP or TCX unit. A transform can span several divisions.
    #[wire(skip)]
    pub blocks: Vec<LpdBlock>,
    /// The first missing model stops the channel before any LPC fields.
    #[wire(skip)]
    pub tail: LpdTail,
    #[wire(skip)]
    carried: Option<CarriedModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LpdBlock {
    /// A transition within LPD carries no separate gain.
    pub fac_data: Option<Vec<AvqIndex>>,
    pub coding: LpdCoding,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LpdCoding {
    Acelp(AcelpFrame),
    Tcx {
        header: TcxHeader,
        spectrum: SpectralWindow,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LpdTail {
    /// The first TCX requires a model the caller could not supply.
    NeedsPreviousWindow {
        fac_data: Option<Vec<AvqIndex>>,
        header: TcxHeader,
    },
    Complete {
        lpc_data: LpcData,
        /// A transition from FD follows the LPC filters and includes a gain.
        transition: Option<FdTransition>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020,syntax="Table 35",semantics="6.2.10.2")]
pub struct FdTransition {
    /// Select the short transition after an eight-short FD window.
    #[wire(reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.5.2.1",role=constraint))]
    pub short_fac_flag: bool,
    /// Gain and vectors of the FD to ACELP transition.
    pub fac_data: FacData,
}

impl FdTransition {
    fn read(
        b: &mut impl BitCursor,
        samples: usize,
        previous: Previous<'_>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let short_fac_flag = b.try_map_bit(f.short_fac_flag, |short| {
            if previous
                .short_window()
                .is_some_and(|expected| expected != short)
            {
                return Err(AACCodecError::InvalidSyntax(
                    "USAC short FAC flag disagrees with the previous window",
                ));
            }
            Ok(short)
        })?;
        let fac_data = b.scope(f.fac_data, |b| FacData::read(b, samples, short_fac_flag))?;
        Ok(Self {
            short_fac_flag,
            fac_data,
        })
    }
}

fn last_tcx(blocks: &[LpdBlock]) -> Option<&SpectralWindow> {
    blocks.iter().rev().find_map(|block| match &block.coding {
        LpdCoding::Acelp(_) => None,
        LpdCoding::Tcx { spectrum, .. } => Some(spectrum),
    })
}

impl LpdPrefix {
    pub fn is_complete(&self) -> bool {
        matches!(self.tail, LpdTail::Complete { .. })
    }

    pub(super) fn terminal_lpc(&self) -> Option<&LpcFilter> {
        match &self.tail {
            LpdTail::Complete { lpc_data, .. } => lpc_data.filters().first(),
            LpdTail::NeedsPreviousWindow { .. } => None,
        }
    }

    pub(super) fn last_model(&self) -> Option<Model<'_>> {
        if !self.is_complete() {
            return None;
        }
        last_tcx(&self.blocks)
            .map(Model::Window)
            .or_else(|| self.carried.as_ref().map(Model::Carried))
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        config: &UsacConfig,
        independent: bool,
        previous: Previous<'_>,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let acelp_core_mode = b.try_map_bits(f.acelp_core_mode, 3, |raw| {
            AcelpCoreMode::try_from(raw as u8)
        })?;
        let codebook = acelp_core_mode
            .layout()
            .map_err(|err| b.field_error(f.acelp_core_mode, err))?;
        let lpd_mode = b.try_map_bits(f.lpd_mode, 5, |raw| LpdMode::try_from(raw as u8))?;
        let bpf_control_info = b.bit(f.bpf_control_info)?;
        let core_mode_last = b.try_map_bit(f.core_mode_last, |bit| {
            let value = CoreMode::from(bit);
            if previous.mode().is_some_and(|expected| expected != value) {
                return Err(AACCodecError::InvalidSyntax(
                    "USAC core_mode_last disagrees with the preceding channel",
                ));
            }
            Ok(value)
        })?;
        let divisions = lpd_mode.divisions();
        let first_lpd = core_mode_last == CoreMode::FrequencyDomain;
        let fac_data_present = b.try_map_bit(f.fac_data_present, |present| {
            if present && divisions[0] != Division::Acelp && (first_lpd || !previous.permits_fac())
            {
                return Err(AACCodecError::InvalidSyntax(
                    "unexpected FAC on USAC transition to TCX",
                ));
            }
            Ok(present)
        })?;
        let plan = Plan {
            frame: config.frame_length(),
            pitch: PitchBook::new(config),
            divisions,
            first_lpd,
            fac_data_present,
            independent,
            codebook,
        };
        let mut blocks = Vec::with_capacity(divisions.len());
        let tail = plan.read_blocks(b, previous, &mut blocks)?;
        // Independence resets the first transform (Table 41). Pure
        // ACELP has none. Keep an available model, including one from
        // pre-roll, without manufacturing history on random access.
        let carried = if divisions == [Division::Acelp; 4] {
            previous.window().map(Model::carry)
        } else {
            None
        };
        Ok(Self {
            acelp_core_mode,
            lpd_mode,
            bpf_control_info,
            core_mode_last,
            fac_data_present,
            blocks,
            tail,
            carried,
        })
    }
}

struct Plan {
    frame: FrameLength,
    pitch: PitchBook,
    divisions: [Division; 4],
    first_lpd: bool,
    fac_data_present: bool,
    independent: bool,
    codebook: Layout<()>,
}

impl Plan {
    fn needs_fac(&self, index: usize) -> bool {
        if index == 0 {
            return !self.first_lpd && self.fac_data_present;
        }
        (self.divisions[index - 1] == Division::Acelp) != (self.divisions[index] == Division::Acelp)
    }

    fn read_blocks(
        &self,
        b: &mut impl MsbBitCursor,
        previous: Previous<'_>,
        blocks: &mut Vec<LpdBlock>,
    ) -> AACCodecResult<LpdTail> {
        let f = &LpdPrefix::F;
        let samples = self.frame.core_samples() as usize;
        let mut k = 0;
        while k < self.divisions.len() {
            let fac_data = self
                .needs_fac(k)
                .then(|| {
                    b.scope_indexed(f.fac_data, k as u32, |b| {
                        FacData::read_indices(b, samples, false)
                    })
                })
                .transpose()?;
            let division = self.divisions[k];
            if division == Division::Acelp {
                let acelp = b.scope_indexed(f.acelp_coding, k as u32, |b| {
                    AcelpFrame::read(b, self.frame, self.codebook, self.pitch)
                })?;
                blocks.push(LpdBlock {
                    fac_data,
                    coding: LpdCoding::Acelp(acelp),
                });
                k += division.span();
                continue;
            }
            let count = division.span();
            let lg = count * samples / self.divisions.len();
            let (header, window) = b.scope_indexed(f.tcx_coding, k as u32, |b| {
                TcxHeader::read(b, lg, self.independent, last_tcx(blocks), previous)
            })?;
            let Some(spectrum) = window else {
                return Ok(LpdTail::NeedsPreviousWindow { fac_data, header });
            };
            blocks.push(LpdBlock {
                fac_data,
                coding: LpdCoding::Tcx { header, spectrum },
            });
            k += count;
        }
        let lpc_data = b.scope(f.lpc_data, |b| LpcData::read(b, self, previous.lpc4()))?;
        let transition = (self.first_lpd && self.fac_data_present)
            .then(|| {
                b.scope(f.fd_transition, |b| {
                    FdTransition::read(b, samples, previous)
                })
            })
            .transpose()?;
        Ok(LpdTail::Complete {
            lpc_data,
            transition,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 41", semantics = "6.2.10")]
#[wire_scope(arith_data, doc = "TCX transform in frequency order.")]
#[wire_computed(
    previous_window_missing,
    local,
    doc = "A prior arithmetic model is needed to decode this transform."
)]
pub struct TcxHeader {
    /// Noise filling parameter.
    pub noise_factor: u8,
    /// Transform gain index.
    pub global_gain: u8,
    /// Only the first transform in a dependent superframe signals reset.
    pub arith_reset_flag: Option<bool>,
}

impl TcxHeader {
    fn read(
        b: &mut impl MsbBitCursor,
        lines: usize,
        independent: bool,
        within: Option<&SpectralWindow>,
        previous: Previous<'_>,
    ) -> AACCodecResult<(Self, Option<SpectralWindow>)> {
        let f = &Self::F;
        let header = Self {
            noise_factor: b.u8_bits(f.noise_factor, 3)?,
            global_gain: b.u8_bits(f.global_gain, 7)?,
            arith_reset_flag: (within.is_none() && !independent)
                .then(|| b.bit(f.arith_reset_flag))
                .transpose()?,
        };
        let prior = if let Some(window) = within {
            Some(Model::Window(window))
        } else if header.arith_reset_flag.unwrap_or(true) {
            None
        } else if let Some(model) = previous.window() {
            Some(model)
        } else {
            b.computed(f.previous_window_missing, || {
                (SyntaxValue::Bool(true), None)
            });
            return Ok((header, None));
        };
        let geometry = Geometry {
            lines,
            coded: lines,
            nonzero_limit: lines,
        };
        let spectrum = b.scope(f.arith_data, |b| SpectralWindow::read(b, geometry, prior))?;
        Ok((header, Some(spectrum)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 40", semantics = "6.2.10")]
#[wire_computed(
    mean_energy_db,
    unit = "dB",
    semantics = "7.14.5",
    doc = "Mean excitation energy for this ACELP division."
)]
pub struct AcelpFrame {
    /// Mean energy classification for the division.
    #[wire(semantics = "7.14.5")]
    pub mean_energy: AcelpMeanEnergy,
    /// Three or four subframes, determined by the core frame length.
    #[wire(rename = "subframe")]
    pub subframes: Vec<AcelpSubframe>,
}

impl AcelpFrame {
    pub(crate) const SUBFRAME_SAMPLES: usize = innovation::SAMPLES;

    fn subframe_count(frame: FrameLength) -> u32 {
        const DIVISIONS: u32 = 4;
        frame.core_samples() / DIVISIONS / Self::SUBFRAME_SAMPLES as u32
    }

    fn read(
        b: &mut impl BitCursor,
        frame: FrameLength,
        codebook: Layout<()>,
        initial: PitchBook,
    ) -> AACCodecResult<Self> {
        let count = Self::subframe_count(frame);
        let mean_energy = AcelpMeanEnergy::read(b, Self::F.mean_energy)?;
        b.computed(Self::F.mean_energy_db, || {
            (SyntaxValue::UInt(u64::from(mean_energy.db())), None)
        });
        let mut subframes = Vec::with_capacity(count as usize);
        let mut pitch = initial;
        for index in 0..count {
            if count == 4 && index == 2 {
                pitch = initial;
            }
            subframes.push(b.scope_indexed(Self::F.subframes, index, |b| {
                AcelpSubframe::read(b, codebook, &mut pitch, mean_energy)
            })?);
        }
        Ok(Self {
            mean_energy,
            subframes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 40", semantics = "6.2.10")]
#[wire_computed(
    pitch_lag_quarters,
    semantics = "7.14.5.1",
    doc = "Adaptive codebook delay in quarter core samples."
)]
#[wire_computed(
    pitch_lag_unavailable,
    local,
    doc = "Core rate outside the supported 6–24 kHz pitch range."
)]
#[wire_computed(pitch_gain, semantics = "7.14.5", doc = "Adaptive codebook gain.")]
#[wire_computed(
    innovation_correction,
    semantics = "7.14.5",
    doc = "Multiplier for the predicted fixed codebook gain."
)]
#[wire_computed(
    innovation_gain,
    semantics = "7.14.5",
    doc = "Fixed codebook gain before smoothing."
)]
#[wire_computed(
    innovation_gain_unavailable,
    local,
    doc = "Pitch sharpening requires a known pitch lag."
)]
pub struct AcelpSubframe {
    /// Absolute or differential adaptive codebook index.
    #[wire(semantics = "7.14.5.1")]
    acb_index: PitchIndex,
    #[wire(skip)]
    pitch_lag: Option<PitchLag>,
    /// Long-term prediction filtering flag.
    #[wire(semantics = "7.14.5.1")]
    pub ltp_filtering_flag: bool,
    /// Fixed codebook ranks and any four-pulse section assignments.
    #[wire(semantics = "7.14.5.2")]
    pub icb_index: AcelpIndex,
    /// Joint gains index.
    #[wire(semantics = "7.14.5")]
    pub gains: AcelpGainIndex,
}

impl AcelpSubframe {
    pub const fn acb_index(&self) -> PitchIndex {
        self.acb_index
    }

    /// Available for core sampling rates from 6 to 24 kHz, inclusive.
    pub const fn pitch_lag(&self) -> Option<PitchLag> {
        self.pitch_lag
    }

    fn read<C: BitCursor>(
        b: &mut C,
        codebook: Layout<()>,
        pitch: &mut PitchBook,
        mean: AcelpMeanEnergy,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let (acb_index, pitch_lag) = pitch.read(b, f.acb_index)?;
        if let Some(lag) = pitch_lag {
            b.computed(f.pitch_lag_quarters, || {
                (SyntaxValue::UInt(u64::from(lag.quarters())), None)
            });
        } else {
            b.computed(f.pitch_lag_unavailable, || (SyntaxValue::Bool(true), None));
        }
        let subframe = Self {
            acb_index,
            pitch_lag,
            ltp_filtering_flag: b.bit(f.ltp_filtering_flag)?,
            icb_index: b.scope(f.icb_index, |b| AcelpIndex::read(b, codebook))?,
            gains: AcelpGainIndex::read(b, f.gains)?,
        };
        if C::TRACING {
            b.computed(f.pitch_gain, || {
                (
                    SyntaxValue::Float(f64::from(subframe.gains.pitch_gain())),
                    None,
                )
            });
            b.computed(f.innovation_correction, || {
                (
                    SyntaxValue::Float(f64::from(subframe.gains.correction())),
                    None,
                )
            });
            if let Some(innovation) = subframe.innovation(mean) {
                b.computed(f.innovation_gain, || {
                    (SyntaxValue::Float(f64::from(innovation.gain())), None)
                });
            } else {
                b.computed(f.innovation_gain_unavailable, || {
                    (SyntaxValue::Bool(true), None)
                });
            }
        }
        Ok(subframe)
    }
}
