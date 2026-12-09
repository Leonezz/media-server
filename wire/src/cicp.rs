//! Normative ITU-T H.273 / ISO/IEC 23091-2 Coding-Independent Code Points (`CICP`)
//! for video colour primaries, transfer characteristics, and matrix coefficients.
//!
//! Shared across `codec-vp8` (`vpcC`), `codec-vp9` (`vp09.*`), `codec-hevc` (VUI), and `codec-av1` (`av1C` / `av01.*`).

use crate::errors::{WireCodecError, WireCodecResult};

/// Validated non-forbidden future-reserved CICP code point (`!= 0` and `!= 3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CicpReservedCode(u8);

impl CicpReservedCode {
    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl From<CicpReservedCode> for u8 {
    #[inline]
    fn from(code: CicpReservedCode) -> Self {
        code.0
    }
}

/// Validated future-reserved CICP matrix coefficient code point (`15..=255`, excluding forbidden `3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CicpReservedMatrixCode(u8);

impl CicpReservedMatrixCode {
    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl From<CicpReservedMatrixCode> for u8 {
    #[inline]
    fn from(code: CicpReservedMatrixCode) -> Self {
        code.0
    }
}

/// ITU-T H.273 Table 2 / ISO/IEC 23091-2 `ColourPrimaries` (codes `0` and `3` are forbidden).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, crate::InspectLabel)]
pub enum CicpColorPrimaries {
    /// `1`: ITU-R BT.709-6 / sRGB / IEC 61966-2-1.
    #[inspect(label = "BT.709")]
    Bt709,
    /// `2`: Unspecified (image characteristics unknown or determined by application).
    #[default]
    Unspecified,
    /// `4`: ITU-R BT.470-6 System M.
    Bt470M,
    /// `5`: ITU-R BT.470-6 System B, G (BT.601 625).
    Bt470Bg,
    /// `6`: ITU-R BT.601-7 525 / SMPTE 170M.
    #[inspect(label = "BT.601")]
    Bt601,
    /// `7`: SMPTE 240M.
    Smpte240,
    /// `8`: Generic film (colour filters using Illuminant C).
    GenericFilm,
    /// `9`: ITU-R BT.2020-2 / BT.2100.
    #[inspect(label = "BT.2020")]
    Bt2020,
    /// `10`: SMPTE ST 428-1 (CIE 1931 XYZ).
    Xyz,
    /// `11`: SMPTE RP 431-2 (DCI-P3).
    #[inspect(label = "DCI-P3")]
    Smpte431,
    /// `12`: SMPTE EG 432-1 (Display P3).
    #[inspect(label = "Display P3")]
    Smpte432,
    /// `22`: EBU Tech. 3213-E.
    Ebu3213,
    /// `13..=21` or `23..=255`: Future ISO/IEC-reserved code points.
    FutureReserved(CicpReservedCode),
}

impl CicpColorPrimaries {
    pub const fn from_u8_opt(val: u8) -> Option<Self> {
        match val {
            0 | 3 => None,
            1 => Some(Self::Bt709),
            2 => Some(Self::Unspecified),
            4 => Some(Self::Bt470M),
            5 => Some(Self::Bt470Bg),
            6 => Some(Self::Bt601),
            7 => Some(Self::Smpte240),
            8 => Some(Self::GenericFilm),
            9 => Some(Self::Bt2020),
            10 => Some(Self::Xyz),
            11 => Some(Self::Smpte431),
            12 => Some(Self::Smpte432),
            22 => Some(Self::Ebu3213),
            other => Some(Self::FutureReserved(CicpReservedCode(other))),
        }
    }

    pub fn try_from_u8(val: u8) -> WireCodecResult<Self> {
        Self::from_u8_opt(val).ok_or_else(|| {
            WireCodecError::Malformed(format!(
                "forbidden ITU-T H.273 ColourPrimaries code {val} (0 and 3 are forbidden)"
            ))
        })
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Bt470M => 4,
            Self::Bt470Bg => 5,
            Self::Bt601 => 6,
            Self::Smpte240 => 7,
            Self::GenericFilm => 8,
            Self::Bt2020 => 9,
            Self::Xyz => 10,
            Self::Smpte431 => 11,
            Self::Smpte432 => 12,
            Self::Ebu3213 => 22,
            Self::FutureReserved(c) => c.0,
        }
    }
}

impl TryFrom<u8> for CicpColorPrimaries {
    type Error = WireCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<CicpColorPrimaries> for u8 {
    #[inline]
    fn from(cp: CicpColorPrimaries) -> Self {
        cp.as_u8()
    }
}

/// ITU-T H.273 Table 3 / ISO/IEC 23091-2 `TransferCharacteristics` (codes `0` and `3` are forbidden).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, crate::InspectLabel)]
pub enum CicpTransferCharacteristics {
    /// `1`: ITU-R BT.709-6.
    #[inspect(label = "BT.709")]
    Bt709,
    /// `2`: Unspecified.
    #[default]
    Unspecified,
    /// `4`: Assumed display gamma 2.2 (ITU-R BT.470-6 System M).
    Gamma22,
    /// `5`: Assumed display gamma 2.8 (ITU-R BT.470-6 System B, G).
    Gamma28,
    /// `6`: ITU-R BT.601-7 / SMPTE 170M.
    #[inspect(label = "BT.601")]
    Bt601,
    /// `7`: SMPTE 240M.
    Smpte240,
    /// `8`: Linear transfer characteristics.
    Linear,
    /// `9`: Logarithmic transfer characteristic (100:1 range).
    Log100,
    /// `10`: Logarithmic transfer characteristic (100 * Sqrt(10) : 1 range).
    Log100Sqrt10,
    /// `11`: IEC 61966-2-4 (xvYCC).
    Iec61966_2_4,
    /// `12`: ITU-R BT.1361-0 extended colour gamut.
    Bt1361,
    /// `13`: IEC 61966-2-1 sRGB / sYCC.
    #[inspect(label = "sRGB")]
    Srgb,
    /// `14`: ITU-R BT.2020-2 (10-bit system).
    #[inspect(label = "BT.2020 10-bit")]
    Bt2020_10Bit,
    /// `15`: ITU-R BT.2020-2 (12-bit system).
    #[inspect(label = "BT.2020 12-bit")]
    Bt2020_12Bit,
    /// `16`: SMPTE ST 2084 / ITU-R BT.2100 Perceptual Quantizer (`PQ`).
    #[inspect(label = "PQ (SMPTE 2084)")]
    Pq,
    /// `17`: SMPTE ST 428-1.
    Smpte428,
    /// `18`: ARIB STD-B67 / ITU-R BT.2100 Hybrid Log-Gamma (`HLG`).
    #[inspect(label = "HLG")]
    Hlg,
    /// `19..=255`: Future ISO/IEC-reserved code points.
    FutureReserved(CicpReservedCode),
}

impl CicpTransferCharacteristics {
    pub const fn from_u8_opt(val: u8) -> Option<Self> {
        match val {
            0 | 3 => None,
            1 => Some(Self::Bt709),
            2 => Some(Self::Unspecified),
            4 => Some(Self::Gamma22),
            5 => Some(Self::Gamma28),
            6 => Some(Self::Bt601),
            7 => Some(Self::Smpte240),
            8 => Some(Self::Linear),
            9 => Some(Self::Log100),
            10 => Some(Self::Log100Sqrt10),
            11 => Some(Self::Iec61966_2_4),
            12 => Some(Self::Bt1361),
            13 => Some(Self::Srgb),
            14 => Some(Self::Bt2020_10Bit),
            15 => Some(Self::Bt2020_12Bit),
            16 => Some(Self::Pq),
            17 => Some(Self::Smpte428),
            18 => Some(Self::Hlg),
            other => Some(Self::FutureReserved(CicpReservedCode(other))),
        }
    }

    pub fn try_from_u8(val: u8) -> WireCodecResult<Self> {
        Self::from_u8_opt(val).ok_or_else(|| {
            WireCodecError::Malformed(format!(
                "forbidden ITU-T H.273 TransferCharacteristics code {val} (0 and 3 are forbidden)"
            ))
        })
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Gamma22 => 4,
            Self::Gamma28 => 5,
            Self::Bt601 => 6,
            Self::Smpte240 => 7,
            Self::Linear => 8,
            Self::Log100 => 9,
            Self::Log100Sqrt10 => 10,
            Self::Iec61966_2_4 => 11,
            Self::Bt1361 => 12,
            Self::Srgb => 13,
            Self::Bt2020_10Bit => 14,
            Self::Bt2020_12Bit => 15,
            Self::Pq => 16,
            Self::Smpte428 => 17,
            Self::Hlg => 18,
            Self::FutureReserved(c) => c.0,
        }
    }
}

impl TryFrom<u8> for CicpTransferCharacteristics {
    type Error = WireCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<CicpTransferCharacteristics> for u8 {
    #[inline]
    fn from(tc: CicpTransferCharacteristics) -> Self {
        tc.as_u8()
    }
}

/// ITU-T H.273 Table 4 / ISO/IEC 23091-2 `MatrixCoefficients` (code `3` is forbidden; `0` is `Identity`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, crate::InspectLabel)]
pub enum CicpMatrixCoefficients {
    /// `0`: Identity (`GBR` / `sRGB` / `XYZ`).
    Identity,
    /// `1`: ITU-R BT.709-6.
    #[inspect(label = "BT.709")]
    Bt709,
    /// `2`: Unspecified.
    #[default]
    Unspecified,
    /// `4`: United States Federal Communications Commission (`FCC`).
    #[inspect(label = "FCC")]
    Fcc,
    /// `5`: ITU-R BT.470-6 System B, G.
    Bt470Bg,
    /// `6`: ITU-R BT.601-7 / SMPTE 170M.
    #[inspect(label = "BT.601")]
    Bt601,
    /// `7`: SMPTE 240M.
    Smpte240,
    /// `8`: YCgCo.
    YCgCo,
    /// `9`: ITU-R BT.2020-2 non-constant luminance (`NCL`).
    #[inspect(label = "BT.2020 NCL")]
    Bt2020Ncl,
    /// `10`: ITU-R BT.2020-2 constant luminance (`CL`).
    #[inspect(label = "BT.2020 CL")]
    Bt2020Cl,
    /// `11`: SMPTE ST 2085.
    Smpte2085,
    /// `12`: Chromaticity-derived non-constant luminance.
    ChromaticityDerivedNcl,
    /// `13`: Chromaticity-derived constant luminance.
    ChromaticityDerivedCl,
    /// `14`: ITU-R BT.2100 `ICtCp`.
    ICtCp,
    /// `15..=255`: Future ISO/IEC-reserved code points.
    FutureReserved(CicpReservedMatrixCode),
}

impl CicpMatrixCoefficients {
    pub const fn from_u8_opt(val: u8) -> Option<Self> {
        match val {
            3 => None,
            0 => Some(Self::Identity),
            1 => Some(Self::Bt709),
            2 => Some(Self::Unspecified),
            4 => Some(Self::Fcc),
            5 => Some(Self::Bt470Bg),
            6 => Some(Self::Bt601),
            7 => Some(Self::Smpte240),
            8 => Some(Self::YCgCo),
            9 => Some(Self::Bt2020Ncl),
            10 => Some(Self::Bt2020Cl),
            11 => Some(Self::Smpte2085),
            12 => Some(Self::ChromaticityDerivedNcl),
            13 => Some(Self::ChromaticityDerivedCl),
            14 => Some(Self::ICtCp),
            other => Some(Self::FutureReserved(CicpReservedMatrixCode(other))),
        }
    }

    pub fn try_from_u8(val: u8) -> WireCodecResult<Self> {
        Self::from_u8_opt(val).ok_or_else(|| {
            WireCodecError::Malformed("forbidden ITU-T H.273 MatrixCoefficients code 3".to_owned())
        })
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Identity => 0,
            Self::Bt709 => 1,
            Self::Unspecified => 2,
            Self::Fcc => 4,
            Self::Bt470Bg => 5,
            Self::Bt601 => 6,
            Self::Smpte240 => 7,
            Self::YCgCo => 8,
            Self::Bt2020Ncl => 9,
            Self::Bt2020Cl => 10,
            Self::Smpte2085 => 11,
            Self::ChromaticityDerivedNcl => 12,
            Self::ChromaticityDerivedCl => 13,
            Self::ICtCp => 14,
            Self::FutureReserved(c) => c.0,
        }
    }
}

impl TryFrom<u8> for CicpMatrixCoefficients {
    type Error = WireCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<CicpMatrixCoefficients> for u8 {
    #[inline]
    fn from(mc: CicpMatrixCoefficients) -> Self {
        mc.as_u8()
    }
}

#[cfg(test)]
mod tests {
    use super::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics};

    #[test]
    fn test_cicp_try_from_and_into_u8_all_codes() {
        for code in 0u8..=255 {
            if matches!(code, 0 | 3) {
                assert!(CicpColorPrimaries::try_from(code).is_err());
                assert!(CicpTransferCharacteristics::try_from(code).is_err());
            } else {
                let cp = CicpColorPrimaries::try_from(code).unwrap();
                assert_eq!(u8::from(cp), code);
                let tc = CicpTransferCharacteristics::try_from(code).unwrap();
                assert_eq!(u8::from(tc), code);
            }

            if code == 3 {
                assert!(CicpMatrixCoefficients::try_from(code).is_err());
            } else {
                let mc = CicpMatrixCoefficients::try_from(code).unwrap();
                assert_eq!(u8::from(mc), code);
            }
        }
    }
}
