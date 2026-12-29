//! ISO/IEC 23003-3 Tables 35, 40 and 94. A superframe has four
//! divisions. Medium and long TCX blocks span multiple divisions.
use super::{AACCodecError, AACCodecResult, CoreMode};
use crate::mpeg4_configuration::usac_specific_config::FrameLength;
use std::borrow::Cow;
use wire_codec::{BitCursor, InspectLabel, WireSchema};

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
#[wire_scope(tcx_coding, doc = "First TCX transform before its arithmetic payload.")]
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
    #[wire(values = CoreMode)]
    pub core_mode_last: CoreMode,
    /// Forward aliasing cancellation at the frame transition.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.5.2.1", role = constraint))]
    pub fac_data_present: bool,
    /// Leading coding units up to the first unresolved payload.
    #[wire(skip)]
    pub data: LpdData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LpdData {
    /// FAC precedes the first division. No following fields are guessed.
    LeadingFac,
    /// Initial run of ACELP divisions, before LPC data or a transition FAC.
    Acelp(Vec<AcelpFrame>),
    /// The first transform's header up to the start of arithmetic coding.
    Tcx(TcxHeader),
}

impl LpdPrefix {
    pub(super) fn read(
        b: &mut impl BitCursor,
        frame: FrameLength,
        independent: bool,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let acelp_core_mode = b.try_map_bits(f.acelp_core_mode, 3, |raw| {
            let mode = AcelpCoreMode::try_from(raw as u8)?;
            // Table 40 assigns widths to all eight codes. Part 7
            // restricts a conforming stream to the first six.
            if matches!(mode, AcelpCoreMode::Bits12 | AcelpCoreMode::Bits16) {
                return Err(AACCodecError::InvalidSyntax(
                    "nonconforming USAC ACELP mode",
                ));
            }
            Ok(mode)
        })?;
        let lpd_mode = b.try_map_bits(f.lpd_mode, 5, |raw| LpdMode::try_from(raw as u8))?;
        let bpf_control_info = b.bit(f.bpf_control_info)?;
        let core_mode_last = b.try_map_bit(f.core_mode_last, |v| {
            Ok::<_, AACCodecError>(CoreMode::from(v))
        })?;
        let fac_data_present = b.bit(f.fac_data_present)?;
        let divisions = lpd_mode.divisions();
        let data = if core_mode_last == CoreMode::LinearPrediction && fac_data_present {
            LpdData::LeadingFac
        } else if divisions[0] == Division::Acelp {
            let mut frames = Vec::new();
            for (index, mode) in divisions.into_iter().enumerate() {
                if mode != Division::Acelp {
                    break;
                }
                frames.push(b.scope_indexed(f.acelp_coding, index as u32, |b| {
                    AcelpFrame::read(b, frame, acelp_core_mode)
                })?);
            }
            LpdData::Acelp(frames)
        } else {
            // A switch from FD to TCX does not carry FAC. The case
            // depending on the previous LPD divisions needs history.
            if fac_data_present {
                return Err(b.field_error(
                    f.fac_data_present,
                    AACCodecError::InvalidSyntax("unexpected FAC on USAC FD to TCX transition"),
                ));
            }
            LpdData::Tcx(b.scope(f.tcx_coding, |b| TcxHeader::read(b, independent))?)
        };
        Ok(Self {
            acelp_core_mode,
            lpd_mode,
            bpf_control_info,
            core_mode_last,
            fac_data_present,
            data,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 41", semantics = "6.2.10")]
pub struct TcxHeader {
    /// Noise filling parameter.
    pub noise_factor: u8,
    /// Transform gain index.
    pub global_gain: u8,
    /// Signalled reset. Independent frames implicitly reset.
    pub arith_reset_flag: Option<bool>,
}

impl TcxHeader {
    fn read(b: &mut impl BitCursor, independent: bool) -> AACCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            noise_factor: b.u8_bits(f.noise_factor, 3)?,
            global_gain: b.u8_bits(f.global_gain, 7)?,
            arith_reset_flag: (!independent)
                .then(|| b.bit(f.arith_reset_flag))
                .transpose()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 40", semantics = "6.2.10")]
pub struct AcelpFrame {
    /// Mean energy classification for the division.
    pub mean_energy: u8,
    /// Three or four subframes, determined by the core frame length.
    #[wire(rename = "subframe")]
    pub subframes: Vec<AcelpSubframe>,
}

impl AcelpFrame {
    fn read(
        b: &mut impl BitCursor,
        frame: FrameLength,
        mode: AcelpCoreMode,
    ) -> AACCodecResult<Self> {
        const DIVISIONS: u32 = 4;
        const SUBFRAME_SAMPLES: u32 = 64;
        let count = frame.core_samples() / DIVISIONS / SUBFRAME_SAMPLES;
        let mean_energy = b.u8_bits(Self::F.mean_energy, 2)?;
        let mut subframes = Vec::with_capacity(count as usize);
        for index in 0..count {
            let absolute = index == 0 || (count == 4 && index == 2);
            subframes.push(b.scope_indexed(Self::F.subframes, index, |b| {
                AcelpSubframe::read(b, mode, absolute)
            })?);
        }
        Ok(Self {
            mean_energy,
            subframes,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PitchIndex {
    Absolute(u16),
    Relative(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 40", semantics = "6.2.10")]
pub struct AcelpSubframe {
    /// Absolute or differential adaptive codebook index.
    pub acb_index: PitchIndex,
    /// Long-term prediction filtering flag.
    pub ltp_filtering_flag: bool,
    /// Unsigned fixed codebook index, including the full 64-bit allocation.
    pub icb_index: u64,
    /// Joint gains index.
    pub gains: u8,
}

impl AcelpSubframe {
    fn read(b: &mut impl BitCursor, mode: AcelpCoreMode, absolute: bool) -> AACCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            acb_index: if absolute {
                PitchIndex::Absolute(b.u16_bits(f.acb_index, 9)?)
            } else {
                PitchIndex::Relative(b.u8_bits(f.acb_index, 6)?)
            },
            ltp_filtering_flag: b.bit(f.ltp_filtering_flag)?,
            icb_index: b.bits(f.icb_index, mode.fixed_codebook_bits())?,
            gains: b.u8_bits(f.gains, 7)?,
        })
    }
}
