//! Per-point syntax in AV2 §§5.11.1–5.11.5. The set header controls
//! presence. Declarations retain their own names and physical positions.

use wire_codec::{BitCursor, FieldSpec, WireSchema, cicp::CicpColorPrimaries};

use crate::{
    content::{
        Av2Color, Av2ColorDescription, Av2ColorDescriptionIdc, Av2ExplicitColor,
        Av2MatrixCoefficients, Av2TransferCharacteristics,
    },
    errors::{Av2CodecError, Av2CodecResult},
    lcr::{Av2LcrConfiguration, Av2LcrInterop},
    seq::{Av2Level, Av2Profile, MAX_NUM_MLAYERS, MAX_NUM_TLAYERS, bounded_uvlc},
};

pub(super) fn reserved_zero<B: BitCursor>(b: &mut B, field: FieldSpec) -> Av2CodecResult<()> {
    b.try_map_bits(field, 2, |v| {
        (v == 0)
            .then_some(())
            .ok_or_else(|| Av2CodecError::invalid(field.descriptor().name, v))
    })
}

/// Aggregate constraints for the complete multistream operating point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ops_aggregate_info", spec = media_standards::AV2, syntax = "5.11.1", semantics = "6.10.3")]
pub struct Av2OpsAggregateInfo {
    /// Multi-sequence configuration from Table A.5.
    #[wire(values = Av2LcrConfiguration)]
    pub ops_config_idc: Av2LcrConfiguration,
    /// Level of the combined multistream operating point.
    #[wire(values = Av2Level)]
    pub ops_aggregate_level_idx: Av2Level,
    /// Maximum tier, high when set.
    #[wire(values = crate::codes::Av2Tier)]
    pub ops_max_tier_flag: bool,
    /// Maximum interoperability point from Table A.3.
    #[wire(values = Av2LcrInterop)]
    pub ops_max_interop: Av2LcrInterop,
}

impl Av2OpsAggregateInfo {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            ops_config_idc: b.try_map_bits(f.ops_config_idc, 6, |v| {
                Av2LcrConfiguration::try_from(v as u8)
            })?,
            ops_aggregate_level_idx: b.try_map_bits(f.ops_aggregate_level_idx, 5, |v| {
                Av2Level::try_from(v as u8)
            })?,
            ops_max_tier_flag: b.bit(f.ops_max_tier_flag)?,
            ops_max_interop: b
                .try_map_bits(f.ops_max_interop, 4, |v| Av2LcrInterop::try_from(v as u8))?,
        })
    }
}

/// Counts within one global point, accumulated in xlayer_id order. Table
/// A.3 limits both each layer and the sum of the declared embedded counts.
pub(super) struct AggregateLayers {
    pub info: Av2OpsAggregateInfo,
    pub extended: u32,
    pub total: u32,
}

impl AggregateLayers {
    fn include(&mut self, count: u8) -> bool {
        let ip = self.info.ops_max_interop;
        self.total += u32::from(count);
        matches!(ip, Av2LcrInterop::Reserved(_))
            || (ip.allows_layers(self.extended, count)
                && (ip != Av2LcrInterop::Ip2 || self.total <= Av2LcrInterop::IP2_MAX_LAYERS))
    }
}

/// Decoder requirements for one extended layer of an operating point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ops_seq_profile_tier_level_info", spec = media_standards::AV2, syntax = "5.11.2", semantics = "6.10.4")]
#[wire_transient(ops_ptl_reserved_2bits, domain = Reserved, doc = "Reserved bits required to be zero.")]
pub struct Av2OpsProfileTierLevel {
    /// Sequence profile required for this layer.
    #[wire(values = Av2Profile)]
    pub ops_seq_profile_idc: Av2Profile,
    /// Level associated with this layer.
    #[wire(values = Av2Level)]
    pub ops_level_idx: Av2Level,
    /// True for high tier, false for main tier.
    #[wire(values = crate::codes::Av2Tier)]
    pub ops_tier_flag: bool,
    /// Number of embedded layers for this extended layer.
    #[wire(domain = Numeric)]
    pub ops_mlayer_count: u8,
}

impl Av2OpsProfileTierLevel {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        aggregate: Option<&mut AggregateLayers>,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_seq_profile_idc = b.try_map_bits(f.ops_seq_profile_idc, 5, |v| {
            let profile = Av2Profile::try_from(v as u8)?;
            if let Some(point) = &aggregate {
                let config = point.info.ops_config_idc;
                // Table A.6. Preserve reserved declarations for inspection.
                if !matches!(config, Av2LcrConfiguration::Reserved(_))
                    && !matches!(profile, Av2Profile::Reserved(_))
                    && !config.allows_profile(profile)
                {
                    return Err(Av2CodecError::invalid("ops_seq_profile_idc", v));
                }
            }
            Ok(profile)
        })?;
        let ops_level_idx = b.try_map_bits(f.ops_level_idx, 5, |v| Av2Level::try_from(v as u8))?;
        let ops_tier_flag = b.try_map_bit(f.ops_tier_flag, |high| {
            // §6.10.2 applies Annex A.4 using this point's tier and level.
            if high
                && (!ops_level_idx.allows_high_tier()
                    || aggregate
                        .as_ref()
                        .is_some_and(|a| !a.info.ops_max_tier_flag))
            {
                return Err(Av2CodecError::invalid("ops_tier_flag", high));
            }
            Ok(high)
        })?;
        let ops_mlayer_count = b.try_map_bits(f.ops_mlayer_count, 3, |v| {
            if v == 0
                || !ops_seq_profile_idc.allows_embedded_layers(v as u8)
                || aggregate.is_some_and(|a| !a.include(v as u8))
            {
                return Err(Av2CodecError::invalid("ops_mlayer_count", v));
            }
            Ok(v as u8)
        })?;
        reserved_zero(b, f.ops_ptl_reserved_2bits)?;
        Ok(Self {
            ops_seq_profile_idc,
            ops_level_idx,
            ops_tier_flag,
            ops_mlayer_count,
        })
    }
}

/// Per-operating-point smoothing buffer parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ops_decoder_model_info", spec = media_standards::AV2, syntax = "5.11.3", semantics = "6.10.5")]
pub struct Av2OpsDecoderModelInfo {
    /// Delay from the first arrival to the first removal.
    #[wire(unit = "1/90000 s", domain = Numeric)]
    pub ops_decoder_buffer_delay: u32,
    /// Encoder contribution to the first arrival time.
    #[wire(unit = "1/90000 s", domain = Numeric)]
    pub ops_encoder_buffer_delay: u32,
    /// Permit late decode times and smoothing buffer underflow.
    #[wire(domain = Flag)]
    pub ops_low_delay_mode_flag: bool,
}

impl Av2OpsDecoderModelInfo {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            ops_decoder_buffer_delay: bounded_uvlc(
                b,
                f.ops_decoder_buffer_delay,
                "ops_decoder_buffer_delay",
                u32::MAX - 1,
            )?,
            ops_encoder_buffer_delay: bounded_uvlc(
                b,
                f.ops_encoder_buffer_delay,
                "ops_encoder_buffer_delay",
                u32::MAX - 1,
            )?,
            ops_low_delay_mode_flag: b.bit(f.ops_low_delay_mode_flag)?,
        })
    }

    /// The invariant in §6.10.5 can be wider than either UVLC operand.
    pub fn total_delay(self) -> u64 {
        u64::from(self.ops_decoder_buffer_delay) + u64::from(self.ops_encoder_buffer_delay)
    }
}

/// Colour triplet present only when the operating point explicitly signals it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_ops_explicit_color", spec = media_standards::AV2, syntax = "5.11.4", semantics = "6.10.6")]
pub struct Av2OpsExplicitColor {
    /// Primaries code from Table 6.14.
    #[wire(values = wire_codec::cicp::CicpColorPrimariesV4)]
    pub ops_color_primaries: CicpColorPrimaries,
    /// Transfer function, including AV2 reservations.
    #[wire(values = Av2TransferCharacteristics)]
    pub ops_transfer_characteristics: Av2TransferCharacteristics,
    /// Matrix transform from Table 6.15.
    #[wire(values = wire_codec::cicp::CicpMatrixCoefficientsV4)]
    pub ops_matrix_coefficients: Av2MatrixCoefficients,
}

/// Colour signalling for one point, independent of its layer and timing maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ops_color_info", spec = media_standards::AV2, syntax = "5.11.4", semantics = "6.10.6")]
pub struct Av2OpsColorInfo {
    /// Preset, explicit triplet selector or unassigned Table 6.13 code.
    #[wire(values = Av2ColorDescriptionIdc)]
    pub ops_color_description_idc: Av2ColorDescriptionIdc,
    /// Three explicitly coded bytes when the selector is zero.
    #[wire(skip)]
    pub explicit: Option<Av2OpsExplicitColor>,
    /// True for full swing, false for studio swing.
    #[wire(domain = Flag)]
    pub ops_full_range_flag: bool,
}

impl Av2OpsColorInfo {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_color_description_idc =
            b.scope(f.ops_color_description_idc, Av2ColorDescription::read_idc)?;
        let explicit = if ops_color_description_idc == Av2ColorDescriptionIdc::Explicit {
            let e = Av2OpsExplicitColor::F;
            Some(Av2OpsExplicitColor {
                ops_color_primaries: b.try_map_bits(e.ops_color_primaries, 8, |v| {
                    CicpColorPrimaries::try_from(v as u8)
                })?,
                ops_transfer_characteristics: b.try_map_bits(
                    e.ops_transfer_characteristics,
                    8,
                    |v| Av2TransferCharacteristics::try_from(v as u8),
                )?,
                ops_matrix_coefficients: b.try_map_bits(e.ops_matrix_coefficients, 8, |v| {
                    Av2MatrixCoefficients::try_from(v as u8)
                })?,
            })
        } else {
            None
        };
        Ok(Self {
            ops_color_description_idc,
            explicit,
            ops_full_range_flag: b.bit(f.ops_full_range_flag)?,
        })
    }

    /// Apply Table 6.13 exactly as for content interpretation, including the
    /// absence of any assigned triplet for reserved selectors.
    pub fn color(self) -> Option<Av2Color> {
        Av2ColorDescription {
            ci_color_description_idc: self.ops_color_description_idc,
            explicit: self.explicit.map(|e| Av2ExplicitColor {
                ci_color_primaries: e.ops_color_primaries,
                ci_transfer_characteristics: e.ops_transfer_characteristics,
                ci_matrix_coefficients: e.ops_matrix_coefficients,
            }),
            ci_full_range_flag: self.ops_full_range_flag,
        }
        .color()
    }
}

/// Embedded and temporal layers retained for one extended layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ops_mlayer_info", spec = media_standards::AV2, syntax = "5.11.5", semantics = "6.10.7")]
#[wire_scope(
    embedded_layer,
    doc = "Temporal selection indexed by the actual embedded layer ID."
)]
pub struct Av2OpsMlayerInfo {
    /// Bit j selects embedded layer j.
    #[wire(binary, domain = Bitmask)]
    pub ops_mlayer_map: u8,
    /// One four-bit temporal mask per selected embedded layer.
    #[wire(binary, domain = Bitmask)]
    ops_tlayer_map: [u8; MAX_NUM_MLAYERS as usize],
}

impl Av2OpsMlayerInfo {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let ops_mlayer_map = b.u8_bits(f.ops_mlayer_map, u32::from(MAX_NUM_MLAYERS))?;
        let mut ops_tlayer_map = [0; MAX_NUM_MLAYERS as usize];
        for m in 0..MAX_NUM_MLAYERS {
            if ops_mlayer_map & (1 << m) != 0 {
                ops_tlayer_map[usize::from(m)] =
                    b.scope_indexed(f.embedded_layer, u32::from(m), |b| {
                        b.u8_bits(f.ops_tlayer_map, MAX_NUM_TLAYERS)
                    })?;
            }
        }
        Ok(Self {
            ops_mlayer_map,
            ops_tlayer_map,
        })
    }

    pub(crate) fn includes(&self, m: u8, t: u8) -> bool {
        self.tlayer_map(m).is_some_and(|mask| mask & (1 << t) != 0)
    }

    /// One bit per (M,T) pair, in the same order as the TU scope.
    pub(crate) fn mask(&self) -> u32 {
        self.ops_tlayer_map
            .iter()
            .rev()
            .fold(0, |mask, &row| (mask << MAX_NUM_TLAYERS) | u32::from(row))
    }

    /// A selected layer may explicitly retain zero temporal layers.
    pub fn tlayer_map(&self, mlayer_id: u8) -> Option<u8> {
        (mlayer_id < MAX_NUM_MLAYERS && self.ops_mlayer_map & (1 << mlayer_id) != 0)
            .then(|| self.ops_tlayer_map[usize::from(mlayer_id)])
    }
}
