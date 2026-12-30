//! ITU-T H.274 V4 §8.34. The exponent precedes the mantissa in both
//! endpoints. Unknown endpoints remain distinct from a missing interval.
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.mi_modality_type", spec = media_standards::H274_V4, clause = "Table 30")]
pub enum VvcModalityType {
    #[inspect(value = 0)]
    Unspecified,
    #[inspect(value = 1)]
    Visible,
    #[inspect(value = 2)]
    Infrared,
    #[inspect(value = 3)]
    Ultraviolet,
    #[inspect(range = 4..=31, status = reserved)]
    Reserved(u8),
}

impl TryFrom<u8> for VvcModalityType {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Unspecified,
            1 => Self::Visible,
            2 => Self::Infrared,
            3 => Self::Ultraviolet,
            4..=31 => Self::Reserved(value),
            _ => return Err(WireCodecError::InvalidData("invalid MI modality type")),
        })
    }
}

impl From<VvcModalityType> for u8 {
    fn from(value: VvcModalityType) -> Self {
        match value {
            VvcModalityType::Unspecified => 0,
            VvcModalityType::Visible => 1,
            VvcModalityType::Infrared => 2,
            VvcModalityType::Ultraviolet => 3,
            VvcModalityType::Reserved(code) => code,
        }
    }
}

impl VvcModalityType {
    // §8.34.2 requires intersection with this inclusive interval.
    fn band_fm(self) -> Option<(u128, u128)> {
        match self {
            Self::Visible => Some((380_000_000, 780_000_000)),
            Self::Infrared => Some((780_000_000, 1_000_000_000_000)),
            Self::Ultraviolet => Some((1_000_000, 380_000_000)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "modality_info", spec = media_standards::H274_V4, syntax = "8.34.1", semantics = "8.34.2")]
#[wire_transient(
    mi_modality_info_cancel_flag,
    domain = Flag,
    doc = "Cancels earlier persistent modality information in output order."
)]
#[wire_transient(
    mi_spectrum_range_present_flag,
    domain = Flag,
    doc = "The two raw wavelength endpoints follow."
)]
pub struct VvcModalityInfo {
    /// Persists in output order for this layer until replacement or CLVS end.
    #[wire(domain = Flag)]
    pub mi_modality_info_persistence_flag: bool,
    /// Electromagnetic radiation source.
    #[wire(values = VvcModalityType)]
    pub mi_modality_type: VvcModalityType,
    /// Explicit optical spectrum endpoints, including unspecified values.
    #[wire(domain = Structure)]
    pub spectrum: Option<VvcWavelengthRange>,
}

impl VvcModalityInfo {
    /// A reserved modality makes the entire message inapplicable.
    pub fn ignored(self) -> bool {
        matches!(self.mi_modality_type, VvcModalityType::Reserved(_))
    }

    /// Ignore the VUI primaries, transfer, matrix and full-range indication
    /// for this picture. The message supplies no replacements for them.
    pub fn ignores_vui_colour(self) -> bool {
        matches!(
            self.mi_modality_type,
            VvcModalityType::Infrared | VvcModalityType::Ultraviolet
        )
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.mi_modality_info_cancel_flag)? {
            return Ok(None);
        }
        let persistence = b.bit(f.mi_modality_info_persistence_flag)?;
        let kind = b.try_map_bits(f.mi_modality_type, 5, |v| {
            VvcModalityType::try_from(v as u8)
        })?;
        let spectrum = b
            .bit(f.mi_spectrum_range_present_flag)?
            .then(|| b.scope(f.spectrum, |b| VvcWavelengthRange::decode(b, kind)))
            .transpose()?;
        Ok(Some(Self {
            mi_modality_info_persistence_flag: persistence,
            mi_modality_type: kind,
            spectrum,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "mi_spectrum_range", spec = media_standards::H274_V4, syntax = "8.34.1", semantics = "8.34.2")]
pub struct VvcWavelengthRange {
    /// Base-ten exponent of the minimum in metres, biased by 15.
    #[wire(domain = Numeric)]
    pub mi_min_wavelength_exponent_plus15: u8,
    /// A zero mantissa leaves the minimum unspecified.
    #[wire(domain = Numeric)]
    pub mi_min_wavelength_mantissa: u16,
    /// Base-ten exponent of the maximum in metres, biased by 15.
    #[wire(domain = Numeric)]
    pub mi_max_wavelength_exponent_plus15: u8,
    /// A zero mantissa leaves the maximum unspecified.
    #[wire(domain = Numeric)]
    pub mi_max_wavelength_mantissa: u16,
}

impl VvcWavelengthRange {
    // Equations (114) and (115). A femtometre is 10^-15 metres.
    // 2047 × 10^31 fits in u128, including at the largest wire exponent.
    fn fm(exponent: u8, mantissa: u16) -> Option<u128> {
        if mantissa == 0 {
            return None;
        }
        10u128
            .checked_pow(exponent.into())?
            .checked_mul(mantissa.into())
    }

    pub fn min_femtometres(self) -> Option<u128> {
        Self::fm(
            self.mi_min_wavelength_exponent_plus15,
            self.mi_min_wavelength_mantissa,
        )
    }

    pub fn max_femtometres(self) -> Option<u128> {
        Self::fm(
            self.mi_max_wavelength_exponent_plus15,
            self.mi_max_wavelength_mantissa,
        )
    }

    fn decode(b: &mut impl BitCursor, kind: VvcModalityType) -> WireCodecResult<Self> {
        let f = Self::F;
        let band = kind.band_fm();
        let min_exp = b.u8_bits(f.mi_min_wavelength_exponent_plus15, 5)?;
        let min = b.try_map_bits(f.mi_min_wavelength_mantissa, 11, |v| {
            let min = v as u16;
            if let (Some(value), Some((_, end))) = (Self::fm(min_exp, min), band)
                && value > end
            {
                return Err(WireCodecError::InvalidData(
                    "minimum wavelength exceeds modality band",
                ));
            }
            Ok(min)
        })?;
        let max_exp = b.u8_bits(f.mi_max_wavelength_exponent_plus15, 5)?;
        let max = b.try_map_bits(f.mi_max_wavelength_mantissa, 11, |v| {
            let max = v as u16;
            if !matches!(kind, VvcModalityType::Reserved(_))
                && let Some(value) = Self::fm(max_exp, max)
                && (Self::fm(min_exp, min).is_some_and(|lo| lo > value)
                    || band.is_some_and(|(start, _)| value < start))
            {
                return Err(WireCodecError::InvalidData(
                    "maximum wavelength below minimum or modality band",
                ));
            }
            Ok(max)
        })?;
        Ok(Self {
            mi_min_wavelength_exponent_plus15: min_exp,
            mi_min_wavelength_mantissa: min,
            mi_max_wavelength_exponent_plus15: max_exp,
            mi_max_wavelength_mantissa: max,
        })
    }
}
