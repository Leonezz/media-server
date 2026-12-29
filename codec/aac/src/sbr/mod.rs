//! MPEG-4 SBR syntax shared by the AAC decoder and the USAC frame reader.
//! This module does not depend on either synthesis or a playback feature.
mod grid;

pub use grid::{EnvelopeGrid, FrameClass};
pub(crate) use grid::{GridFormat, USAC_SLOTS};
#[cfg(feature = "decode")]
pub(crate) use grid::{MAX_AAC_FIXED, fixed_borders};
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
        independent: bool,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let mut bs_df_env = [false; grid::MAX_FIXED];
        let mut bs_df_noise = [false; MAX_NOISE_FLOORS];
        let (env, noise) = layout.lengths();
        let first = usize::from(independent);
        for (i, flag) in bs_df_env[..env].iter_mut().enumerate().skip(first) {
            *flag = b.scope_indexed(f.envelope, i as u32, |b| r.flag(b, f.bs_df_env))?;
        }
        for (i, flag) in bs_df_noise[..noise].iter_mut().enumerate().skip(first) {
            *flag = b.scope_indexed(f.noise, i as u32, |b| r.flag(b, f.bs_df_noise))?;
        }
        Ok(Self {
            layout,
            bs_df_env,
            bs_df_noise,
        })
    }
}
