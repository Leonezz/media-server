use super::{Decorrelation, MpsResolution, StereoConfig, TemporalShaping};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, BitWrite, FieldSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 16", semantics = "6.1.12")]
#[wire_transient(
    bs_ott_bands_phase_present,
    doc = "Phase band count is explicitly transmitted."
)]
pub struct Mps212Config {
    /// Frequency resolution of the parametric stereo stage.
    #[wire(values = MpsResolution)]
    pub bs_freq_res: MpsResolution,
    /// Fixed downmix gain index.
    pub bs_fixed_gain_dmx: u8,
    /// Temporal shaping mode.
    #[wire(values = TemporalShaping)]
    pub bs_temp_shape_config: TemporalShaping,
    /// Decorrelation filter mode.
    #[wire(values = Decorrelation)]
    pub bs_decorr_config: Decorrelation,
    /// Multiple parameter sets per frame may be present.
    pub bs_high_rate_mode: bool,
    /// Interchannel phase difference coding.
    pub bs_phase_coding: bool,
    /// The transmitted count before applying the residual constraint.
    pub bs_ott_bands_phase: Option<u8>,
    /// Only present for a two-channel core with MPS.
    pub residual: Option<Residual>,
    /// Envelope quantization for GES. USAC conformance requires zero.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.2.2.10", role = constraint))]
    pub bs_env_quant_mode: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 16", semantics = "6.1.12")]
pub struct Residual {
    /// Number of MPS bands with residual data.
    pub bs_residual_bands: u8,
    /// Use the pseudo-left/right representation.
    pub bs_pseudo_lr: bool,
}

impl Mps212Config {
    /// Effective count after Table 109 defaults and the Table 16 maximum.
    pub fn phase_bands(&self) -> u8 {
        let signalled = self
            .bs_ott_bands_phase
            .unwrap_or_else(|| self.bs_freq_res.default_phase_bands());
        signalled.max(self.residual.map_or(0, |r| r.bs_residual_bands))
    }

    pub(super) fn read(b: &mut impl BitCursor, stereo: StereoConfig) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bs_freq_res = b.try_map_bits(f.bs_freq_res, 3, |v| MpsResolution::try_from(v as u8))?;
        let bs_fixed_gain_dmx = b.u8_bits(f.bs_fixed_gain_dmx, 3)?;
        let bs_temp_shape_config = b.try_map_bits(f.bs_temp_shape_config, 2, |v| {
            TemporalShaping::try_from(v as u8)
        })?;
        let bs_decorr_config =
            b.try_map_bits(f.bs_decorr_config, 2, |v| Decorrelation::try_from(v as u8))?;
        let bs_high_rate_mode = b.bit(f.bs_high_rate_mode)?;
        let bs_phase_coding = b.bit(f.bs_phase_coding)?;
        let bs_ott_bands_phase = b
            .bit(f.bs_ott_bands_phase_present)?
            .then(|| read_bands(b, f.bs_ott_bands_phase, bs_freq_res))
            .transpose()?;
        let residual = stereo
            .has_residual()
            .then(|| {
                b.scope(f.residual, |b| {
                    let r = &Residual::F;
                    Ok::<_, AACCodecError>(Residual {
                        bs_residual_bands: read_bands(b, r.bs_residual_bands, bs_freq_res)?,
                        bs_pseudo_lr: b.bit(r.bs_pseudo_lr)?,
                    })
                })
            })
            .transpose()?;
        let bs_env_quant_mode = (bs_temp_shape_config == TemporalShaping::Ges)
            .then(|| {
                b.try_map_bit(f.bs_env_quant_mode, |v| {
                    if v {
                        return Err(AACCodecError::InvalidSyntax(
                            "USAC MPS envelope quantization mode must be zero",
                        ));
                    }
                    Ok(v)
                })
            })
            .transpose()?;
        Ok(Self {
            bs_freq_res,
            bs_fixed_gain_dmx,
            bs_temp_shape_config,
            bs_decorr_config,
            bs_high_rate_mode,
            bs_phase_coding,
            bs_ott_bands_phase,
            residual,
            bs_env_quant_mode,
        })
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(3, u8::from(self.bs_freq_res).into())?;
        w.write_bits(3, self.bs_fixed_gain_dmx.into())?;
        w.write_bits(2, u8::from(self.bs_temp_shape_config).into())?;
        w.write_bits(2, u8::from(self.bs_decorr_config).into())?;
        w.write_bit(self.bs_high_rate_mode);
        w.write_bit(self.bs_phase_coding);
        w.write_bit(self.bs_ott_bands_phase.is_some());
        if let Some(value) = self.bs_ott_bands_phase {
            w.write_bits(5, value.into())?;
        }
        if let Some(value) = self.residual {
            w.write_bits(5, value.bs_residual_bands.into())?;
            w.write_bit(value.bs_pseudo_lr);
        }
        if let Some(value) = self.bs_env_quant_mode {
            w.write_bit(value);
        }
        Ok(())
    }
}

fn read_bands(
    b: &mut impl BitCursor,
    field: FieldSpec,
    resolution: MpsResolution,
) -> AACCodecResult<u8> {
    b.try_map_bits(field, 5, |v| {
        if v > resolution.bands().into() {
            return Err(AACCodecError::InvalidSyntax(
                "MPS band count exceeds frequency resolution",
            ));
        }
        Ok(v as u8)
    })
}
