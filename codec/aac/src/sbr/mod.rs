//! MPEG-4 SBR syntax shared by the AAC decoder and the USAC frame reader.
//! This module does not depend on either synthesis or a playback feature.
mod books;
mod coding;
mod grid;

pub(crate) use coding::{BandCoding, scale_order};
pub use coding::{
    EnvelopeBalance, EnvelopeLevel, Harmonics, NoiseBalance, NoiseLevel,
    ScaleFactors as SbrScaleFactors, ScaleKind, Start as SbrStart,
};

pub use grid::{EnvelopeGrid, FrameClass};
pub(crate) use grid::{GridFormat, USAC_SLOTS};
#[cfg(feature = "decode")]
pub(crate) use grid::{MAX_AAC_FIXED, MAX_FIXED, fixed_borders};
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireSchema};

/// The AAC decoder enforces a FIL-local bound and tracks offsets for
/// reconstruction. USAC already has an exact AU cursor. Keep those two
/// policies at the call sites and share the actual field order and checks.
pub(crate) trait SbrInput {
    type Error: From<WireCodecError> + std::fmt::Display;

    fn number(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
    ) -> Result<u8, Self::Error>;
    fn flag(&mut self, b: &mut impl BitCursor, field: FieldSpec) -> Result<bool, Self::Error>;
    fn invalid(
        &self,
        b: &mut impl BitCursor,
        field: FieldSpec,
        width: u32,
        value: u8,
        reason: &'static str,
    ) -> Self::Error;
}

/// At most two noise floors per channel, even for eight envelopes.
const MAX_NOISE_FLOORS: usize = 2;

/// Each channel uses a bounded number of flag slots. PVC codes only
/// noise directions. The other layouts code both lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DifferentialLayout {
    Envelopes(usize),
    Pvc(usize),
}

impl DifferentialLayout {
    fn lengths(self) -> (usize, usize) {
        match self {
            Self::Envelopes(n) => (n, n.min(MAX_NOISE_FLOORS)),
            Self::Pvc(n) => (0, n),
        }
    }
}

/// Constraints on each channel's first differential symbols. The syntax
/// omits them on independent USAC frames. On a reset they are present
/// and must select frequency coding (ISO/IEC 14496-4:2004/Amd.8:2005
/// §6.6.17.1.2.1.4). Noise does not depend on envelope amplitude steps.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DifferentialStart {
    Independent,
    Frequency,
    FrequencyEnvelope,
    Explicit,
}

impl DifferentialStart {
    pub(crate) fn explicit(reset: bool, prior: Option<bool>, coarse: Option<bool>) -> Self {
        if reset {
            Self::Frequency
        } else if prior.zip(coarse).is_some_and(|(old, new)| old != new) {
            Self::FrequencyEnvelope
        } else {
            Self::Explicit
        }
    }
}

/// Time differential flags in envelope order. An independent USAC frame
/// omits the first flag of each nonempty list, inferring frequency coding.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sbr_dtdf", spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2.8", semantics = "4.5.2.8",
reference(spec = media_standards::ISO_23003_3_2020, clause = "Table 52", role = syntax))]
#[wire_scope(envelope, doc = "Differential direction for one envelope.")]
#[wire_scope(noise, doc = "Differential direction for one noise floor.")]
pub struct DifferentialCoding {
    #[wire(skip)]
    layout: DifferentialLayout,
    /// Time (true) or frequency (false) for the envelope levels.
    bs_df_env: [bool; grid::MAX_FIXED],
    /// Time (true) or frequency (false) for each noise segment.
    bs_df_noise: [bool; MAX_NOISE_FLOORS],
}

impl DifferentialCoding {
    /// Chronological flags including any inferred first flag. Empty for PVC.
    pub fn envelope(&self) -> &[bool] {
        &self.bs_df_env[..self.layout.lengths().0]
    }

    pub fn noise(&self) -> &[bool] {
        &self.bs_df_noise[..self.layout.lengths().1]
    }

    pub(crate) fn read<R: SbrInput>(
        b: &mut impl BitCursor,
        r: &mut R,
        layout: DifferentialLayout,
        start: DifferentialStart,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let mut bs_df_env = [false; grid::MAX_FIXED];
        let mut bs_df_noise = [false; MAX_NOISE_FLOORS];
        let (env, noise) = layout.lengths();
        let first = usize::from(start == DifferentialStart::Independent);
        for (i, flag) in bs_df_env[..env].iter_mut().enumerate().skip(first) {
            *flag = b.scope_indexed(f.envelope, i as u32, |b| {
                let time = r.flag(b, f.bs_df_env)?;
                if time && i == 0 && start != DifferentialStart::Explicit {
                    return Err(r.invalid(
                        b,
                        f.bs_df_env,
                        1,
                        1,
                        "SBR envelope cannot use time differences after a band or amplitude reset",
                    ));
                }
                Ok(time)
            })?;
        }
        for (i, flag) in bs_df_noise[..noise].iter_mut().enumerate().skip(first) {
            *flag = b.scope_indexed(f.noise, i as u32, |b| {
                let time = r.flag(b, f.bs_df_noise)?;
                if time && i == 0 && start == DifferentialStart::Frequency {
                    return Err(r.invalid(
                        b,
                        f.bs_df_noise,
                        1,
                        1,
                        "SBR noise cannot use time differences after a band reset",
                    ));
                }
                Ok(time)
            })?;
        }
        Ok(Self {
            layout,
            bs_df_env,
            bs_df_noise,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "aac.sbr.bs_invf_mode", spec = media_standards::ISO_14496_3_2019, clause = "4.6.18.6")]
#[repr(u8)]
pub enum InverseFilterMode {
    Off = 0,
    Low = 1,
    Mid = 2,
    High = 3,
}

impl TryFrom<u8> for InverseFilterMode {
    type Error = crate::errors::AACCodecError;

    fn try_from(raw: u8) -> Result<Self, Self::Error> {
        match raw {
            0 => Ok(Self::Off),
            1 => Ok(Self::Low),
            2 => Ok(Self::Mid),
            3 => Ok(Self::High),
            _ => Err(crate::errors::AACCodecError::InvalidSyntax(
                "invalid SBR inverse filtering mode",
            )),
        }
    }
}

impl From<InverseFilterMode> for u8 {
    fn from(mode: InverseFilterMode) -> Self {
        mode as u8
    }
}

/// Inverse filtering is transmitted once per noise band, not once per
/// noise envelope. A coupled pair shares all of these modes.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="sbr_invf",spec = media_standards::ISO_14496_3_2019, syntax="Table 4.76",semantics="4.6.18.6", reference(spec=media_standards::ISO_23003_3_2020,clause="Table 55", role=syntax))]
#[wire_scope(band, doc = "One noise band.")]
pub struct InverseFiltering {
    /// Inverse filtering strength in ascending frequency order.
    #[wire(values=InverseFilterMode)]
    pub bs_invf_mode: Vec<InverseFilterMode>,
}

impl InverseFiltering {
    pub(crate) fn read<R: SbrInput>(
        b: &mut impl BitCursor,
        r: &mut R,
        frequencies: &crate::mpeg4_configuration::sbr_header::SbrFrequencies,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let mut bs_invf_mode = Vec::with_capacity(frequencies.noise_borders().len() - 1);
        for (i, _) in frequencies.noise_borders().windows(2).enumerate() {
            bs_invf_mode.push(b.scope_indexed(f.band, i as u32, |b| {
                let raw = r.number(b, f.bs_invf_mode, 2)?;
                InverseFilterMode::try_from(raw).map_err(|_| {
                    r.invalid(
                        b,
                        f.bs_invf_mode,
                        2,
                        raw,
                        "invalid SBR inverse filtering mode",
                    )
                })
            })?);
        }
        Ok(Self { bs_invf_mode })
    }
}
