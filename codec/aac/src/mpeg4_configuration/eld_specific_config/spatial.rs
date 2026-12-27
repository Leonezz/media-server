//! Low-delay MPEG Surround configuration, ISO/IEC 23003-2:2018 Annex B.
//! Each extension is aligned relative to its own start, which may be in
//! the middle of an ASC octet. Never read through its declared boundary.
use super::{
    ExtensionBytes, SamplingFrequency, SamplingFrequencyIndex,
    reader::{frequency_index, frequency_payload},
    writer::validate_frequency,
};
use crate::errors::{AACCodecError, AACCodecResult};
use wire_codec::{BitCursor, BitEncode, BitWrite, InspectLabel, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.ld_mps.tree", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum SpatialTree {
    Tree5151 = 0,
    Tree5152 = 1,
    Tree525 = 2,
    Tree7271 = 3,
    Tree7272 = 4,
    Tree7571 = 5,
    Tree7572 = 6,
    Tree212 = 7,
    #[inspect(range = 8..=15, status = reserved)]
    Reserved(u8),
}

impl SpatialTree {
    /// Even when the spatial layer owns the remaining syntax, a known
    /// tree cannot consist of just the common two-octet header.
    fn check_tail(self, octets: usize) -> AACCodecResult<()> {
        let minimum = match self {
            Self::Tree212 => 2,
            Self::Reserved(_) => 0,
            _ => 1,
        };
        if octets < minimum {
            return Err(AACCodecError::InvalidSyntax(
                "LD-MPS tree configuration exceeds extension length",
            ));
        }
        Ok(())
    }

    /// (input channels, rendered channels) for the declared spatial tree.
    pub fn channels(self) -> Option<(u8, u8)> {
        Some(match self {
            Self::Tree5151 | Self::Tree5152 => (1, 6),
            Self::Tree525 => (2, 6),
            Self::Tree7271 | Self::Tree7272 => (2, 8),
            Self::Tree7571 | Self::Tree7572 => (6, 8),
            Self::Tree212 => (1, 2),
            Self::Reserved(_) => return None,
        })
    }
}

impl TryFrom<u8> for SpatialTree {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            0 => Ok(Self::Tree5151),
            1 => Ok(Self::Tree5152),
            2 => Ok(Self::Tree525),
            3 => Ok(Self::Tree7271),
            4 => Ok(Self::Tree7272),
            5 => Ok(Self::Tree7571),
            6 => Ok(Self::Tree7572),
            7 => Ok(Self::Tree212),
            8..=15 => Ok(Self::Reserved(value)),
            _ => Err(AACCodecError::InvalidSyntax("invalid spatial tree code")),
        }
    }
}

impl From<SpatialTree> for u8 {
    fn from(tree: SpatialTree) -> Self {
        match tree {
            SpatialTree::Tree5151 => 0,
            SpatialTree::Tree5152 => 1,
            SpatialTree::Tree525 => 2,
            SpatialTree::Tree7271 => 3,
            SpatialTree::Tree7272 => 4,
            SpatialTree::Tree7571 => 5,
            SpatialTree::Tree7572 => 6,
            SpatialTree::Tree212 => 7,
            SpatialTree::Reserved(value) => value,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.ld_mps.frequency_resolution", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum SpatialResolution {
    Bands23 = 1,
    Bands15 = 2,
    Bands12 = 3,
    Bands9 = 4,
    Bands7 = 5,
    Bands5 = 6,
    Bands4 = 7,
}

impl SpatialResolution {
    /// Number of full-band parameters before frequency grouping.
    pub const fn bands(self) -> usize {
        match self {
            Self::Bands23 => 23,
            Self::Bands15 => 15,
            Self::Bands12 => 12,
            Self::Bands9 => 9,
            Self::Bands7 => 7,
            Self::Bands5 => 5,
            Self::Bands4 => 4,
        }
    }
}

impl TryFrom<u8> for SpatialResolution {
    type Error = AACCodecError;
    fn try_from(value: u8) -> AACCodecResult<Self> {
        match value {
            1 => Ok(Self::Bands23),
            2 => Ok(Self::Bands15),
            3 => Ok(Self::Bands12),
            4 => Ok(Self::Bands9),
            5 => Ok(Self::Bands7),
            6 => Ok(Self::Bands5),
            7 => Ok(Self::Bands4),
            _ => Err(AACCodecError::InvalidSyntax(
                "reserved LD-MPS frequency resolution",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.ld_mps.quantization", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum Quantization {
    Fine = 0,
    Ebq1 = 1,
    Ebq2 = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.ld_mps.temporal_shaping", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum TemporalShaping {
    NoWhitening = 0,
    Whitening = 1,
    Envelope = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "aac.ld_mps.decorrelation", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum Decorrelation {
    Mode0 = 0,
    Mode1 = 1,
    Mode2 = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_2_2018, syntax = "Annex B", semantics = "Annex B")]
#[wire_transient(bs_sampling_frequency_index, values = SamplingFrequencyIndex, doc = "Downmix frequency index after LD-SBR, or an escape followed by an explicit rate.")]
pub struct LdSpatialConfig {
    /// Sampling rate of the downmix. Only an escape carries a 24-bit field.
    #[wire(unit = "Hz")]
    pub bs_sampling_frequency: SamplingFrequency,
    /// Number of spatial time slots minus one.
    pub bs_frame_length: u8,
    /// Resolution of the spatial parameter bands.
    #[wire(values = SpatialResolution)]
    pub bs_freq_res: SpatialResolution,
    /// Downmix and output channel tree.
    #[wire(values = SpatialTree)]
    bs_tree_config: SpatialTree,
    /// Parameters for the one-to-two-channel tree.
    stereo: Option<StereoConfig>,
    /// Further spatial-layer extensions, or tree-specific configuration
    /// outside the scope of the stereo parser.
    pub additional: ExtensionBytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_2_2018, syntax = "Annex B", semantics = "Annex B")]
pub struct StereoConfig {
    /// Quantization mode for spatial parameters.
    #[wire(values = Quantization)]
    pub bs_quant_mode: Quantization,
    /// The downmix may use arbitrary scaling.
    pub bs_arbitrary_downmix: bool,
    /// Index selecting the fixed downmix gain.
    pub bs_fixed_gain_dmx: u8,
    /// Temporal shaping mode.
    #[wire(values = TemporalShaping)]
    pub bs_temp_shape_config: TemporalShaping,
    /// Decorrelation filter selection.
    #[wire(values = Decorrelation)]
    pub bs_decorr_config: Decorrelation,
    /// Envelope quantization, only present with envelope shaping.
    pub bs_env_quant_mode: Option<bool>,
    /// Alignment bits relative to the start of LDSpatialSpecificConfig().
    pub byte_alignment: u8,
}

impl LdSpatialConfig {
    const FRAME_LENGTH_BITS: u32 = 5;
    pub(crate) const MAX_TIME_SLOTS: u32 = 1 << Self::FRAME_LENGTH_BITS;

    pub fn tree(&self) -> SpatialTree {
        self.bs_tree_config
    }
    pub fn stereo(&self) -> Option<&StereoConfig> {
        self.stereo.as_ref()
    }
    pub fn sample_rate(&self) -> Option<u32> {
        self.bs_sampling_frequency.clock_hz()
    }
    pub fn time_slots(&self) -> u32 {
        1 + u32::from(self.bs_frame_length)
    }

    pub(super) fn read(b: &mut impl BitCursor, length: usize) -> AACCodecResult<Self> {
        let f = &Self::F;
        // The outer record guarantees the two-octet common header. The
        // escape inserts three octets before the rest of that header.
        let bs_sampling_frequency_index =
            b.try_map_bits(f.bs_sampling_frequency_index, 4, frequency_index)?;
        let mut rest = length - 2;
        if bs_sampling_frequency_index == SamplingFrequencyIndex::Escape {
            rest = rest.checked_sub(3).ok_or_else(|| {
                b.field_error(
                    f.bs_sampling_frequency_index,
                    AACCodecError::InvalidSyntax("LD-MPS frequency exceeds extension length"),
                )
            })?;
        }
        let bs_sampling_frequency =
            frequency_payload(b, bs_sampling_frequency_index, f.bs_sampling_frequency)?;
        let bs_frame_length = b.u8_bits(f.bs_frame_length, Self::FRAME_LENGTH_BITS)?;
        let bs_freq_res =
            b.try_map_bits(f.bs_freq_res, 3, |v| SpatialResolution::try_from(v as u8))?;
        let bs_tree_config =
            b.try_map_bits(f.bs_tree_config, 4, |v| SpatialTree::try_from(v as u8))?;
        bs_tree_config
            .check_tail(rest)
            .map_err(|e| b.field_error(f.bs_tree_config, e))?;
        let stereo = if bs_tree_config == SpatialTree::Tree212 {
            rest -= 2;
            Some(b.scope(f.stereo, StereoConfig::read)?)
        } else {
            None
        };
        let additional = b.scope(f.additional, |b| ExtensionBytes::read(b, rest))?;
        Ok(Self {
            bs_sampling_frequency,
            bs_frame_length,
            bs_freq_res,
            bs_tree_config,
            stereo,
            additional,
        })
    }

    fn tail_len(&self) -> usize {
        2 * usize::from(self.stereo.is_some()) + self.additional.other_byte.len()
    }

    pub(super) fn byte_len(&self) -> usize {
        2 + 3 * usize::from(matches!(
            self.bs_sampling_frequency,
            SamplingFrequency::Explicit(_)
        )) + self.tail_len()
    }

    pub(super) fn validate(&self) -> AACCodecResult<()> {
        self.bs_tree_config.check_tail(self.tail_len())?;
        validate_frequency(self.bs_sampling_frequency)?;
        if self.time_slots() > Self::MAX_TIME_SLOTS {
            return Err(AACCodecError::InvalidSyntax(
                "LD-MPS frame length exceeds its bit width",
            ));
        }
        if let Some(stereo) = &self.stereo {
            stereo.validate()?;
        }
        Ok(())
    }

    pub(super) fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        self.bs_sampling_frequency.encode_bits(w)?;
        w.write_bits(Self::FRAME_LENGTH_BITS, self.bs_frame_length.into())?;
        w.write_bits(3, self.bs_freq_res as u64)?;
        w.write_bits(4, u8::from(self.bs_tree_config).into())?;
        if let Some(stereo) = &self.stereo {
            stereo.write(w)?;
        }
        w.write_bytes(&self.additional.other_byte)?;
        Ok(())
    }
}

impl StereoConfig {
    fn read(b: &mut impl BitCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bs_quant_mode = b.try_map_bits(f.bs_quant_mode, 2, |value| match value {
            0 => Ok(Quantization::Fine),
            1 => Ok(Quantization::Ebq1),
            2 => Ok(Quantization::Ebq2),
            _ => Err(AACCodecError::InvalidSyntax(
                "reserved LD-MPS quantization mode",
            )),
        })?;
        let bs_arbitrary_downmix = b.bit(f.bs_arbitrary_downmix)?;
        let bs_fixed_gain_dmx = b.u8_bits(f.bs_fixed_gain_dmx, 3)?;
        let bs_temp_shape_config =
            b.try_map_bits(f.bs_temp_shape_config, 2, |value| match value {
                0 => Ok(TemporalShaping::NoWhitening),
                1 => Ok(TemporalShaping::Whitening),
                2 => Ok(TemporalShaping::Envelope),
                _ => Err(AACCodecError::InvalidSyntax(
                    "reserved LD-MPS temporal shaping mode",
                )),
            })?;
        let bs_decorr_config = b.try_map_bits(f.bs_decorr_config, 2, |value| match value {
            0 => Ok(Decorrelation::Mode0),
            1 => Ok(Decorrelation::Mode1),
            2 => Ok(Decorrelation::Mode2),
            _ => Err(AACCodecError::InvalidSyntax(
                "reserved LD-MPS decorrelation mode",
            )),
        })?;
        let bs_env_quant_mode = (bs_temp_shape_config == TemporalShaping::Envelope)
            .then(|| b.bit(f.bs_env_quant_mode))
            .transpose()?;
        let byte_alignment =
            b.u8_bits(f.byte_alignment, 6 - u32::from(bs_env_quant_mode.is_some()))?;
        Ok(Self {
            bs_quant_mode,
            bs_arbitrary_downmix,
            bs_fixed_gain_dmx,
            bs_temp_shape_config,
            bs_decorr_config,
            bs_env_quant_mode,
            byte_alignment,
        })
    }

    fn alignment_bits(&self) -> u32 {
        6 - u32::from(self.bs_env_quant_mode.is_some())
    }

    fn validate(&self) -> AACCodecResult<()> {
        if (self.bs_temp_shape_config == TemporalShaping::Envelope)
            != self.bs_env_quant_mode.is_some()
        {
            return Err(AACCodecError::InvalidSyntax(
                "inconsistent LD-MPS envelope quantization",
            ));
        }
        if self.bs_fixed_gain_dmx >= 1 << 3 || self.byte_alignment >= 1 << self.alignment_bits() {
            return Err(AACCodecError::InvalidSyntax(
                "LD-MPS stereo field exceeds its bit width",
            ));
        }
        Ok(())
    }

    fn write(&self, w: &mut (impl BitWrite + ?Sized)) -> AACCodecResult<()> {
        w.write_bits(2, self.bs_quant_mode as u64)?;
        w.write_bit(self.bs_arbitrary_downmix);
        w.write_bits(3, self.bs_fixed_gain_dmx.into())?;
        w.write_bits(2, self.bs_temp_shape_config as u64)?;
        w.write_bits(2, self.bs_decorr_config as u64)?;
        if let Some(quant) = self.bs_env_quant_mode {
            w.write_bit(quant);
        }
        w.write_bits(self.alignment_bits(), self.byte_alignment.into())?;
        Ok(())
    }
}
