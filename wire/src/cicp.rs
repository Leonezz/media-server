//! Video colour code points by publication. VP-ISOBMFF 1.0 and 1.1 cite
//! ISO/IEC 23001-8:2016. ITU-T H.273 (12/2016), used by AV1, also incorporates
//! Amendment 1. H.273 (07/2024) adds three more matrix coefficients.
//!
//! The code-point allocation and a parser's acceptance policy are independent.
//! In particular, all editions reserve the isolated low codes and the upper
//! ranges. A decoder can retain the original code even when it must interpret
//! a reserved value as unspecified.
//!
//! A reserved primary cannot be reused to bypass the transfer codebook.
//!
//! ```compile_fail
//! use wire_codec::cicp::{CicpColorPrimaries, CicpTransferCharacteristics};
//! if let CicpColorPrimaries::FutureReserved(code) = CicpColorPrimaries::try_from(13u8).unwrap() {
//!     let _ = CicpTransferCharacteristics::FutureReserved(code);
//! }
//! ```
//!
//! A reservation cannot be transplanted into a later edition that assigns it.
//!
//! ```compile_fail
//! use wire_codec::cicp::{CicpTransferCharacteristics, CicpTransferCharacteristicsIso2016};
//! if let CicpTransferCharacteristicsIso2016::FutureReserved(code) =
//!     CicpTransferCharacteristicsIso2016::try_from(18u8).unwrap()
//! {
//!     let _ = CicpTransferCharacteristics::FutureReserved(code);
//! }
//! ```

use crate::{
    DocumentKind, InspectValues, Publisher, RefRole, Spec, ValueTable,
    errors::{WireCodecError, WireCodecResult},
};

// The bibliography re-exports these same objects. Keeping them alongside the
// tables avoids a dependency from wire-codec back to media-standards.
pub static ISO_23001_8_2016: Spec = Spec {
    publisher: Publisher::IsoIec,
    id: "ISO/IEC 23001-8",
    edition: "2016",
    title: "MPEG systems technologies — Part 8: Coding-independent code points",
    url: Some("https://www.iso.org/standard/69661.html"),
    kind: DocumentKind::Specification,
};

pub static H273_V1: Spec = Spec {
    publisher: Publisher::ItuT,
    id: "ITU-T H.273",
    edition: "2016-12",
    title: "Coding-independent code points for video signal type identification",
    url: Some("https://www.itu.int/rec/T-REC-H.273-201612-S/en"),
    kind: DocumentKind::Specification,
};

pub static H273_V4: Spec = Spec {
    edition: "2024-07",
    url: Some("https://www.itu.int/rec/T-REC-H.273-202407-I/en"),
    ..H273_V1
};

// Each reserved payload belongs to one domain. For example, code 13 is a
// reserved primary but an assigned transfer characteristic.
macro_rules! cicp_codes {
    (
        $ty:ident, $reserved:ident, $name:tt, $table:tt, $spec:ident, $clause:tt;
        unspecified $unspecified:tt;
        reserved [$($low:tt),+] [$($start:tt..=$end:tt),+];
        $($code:tt => $variant:ident, $label:tt, $summary:tt;)+
    ) => {
        /// A reserved code validated for this specific CICP table.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $reserved(u8);

        impl $reserved {
            pub const fn get(self) -> u8 { self.0 }
        }

        impl From<$reserved> for u8 {
            fn from(value: $reserved) -> Self { value.get() }
        }

        impl From<$reserved> for u64 {
            fn from(value: $reserved) -> Self { Self::from(value.get()) }
        }

        #[doc = $name]
        #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, crate::InspectLabel)]
        #[inspect(table = $table, spec = $spec, clause = $clause)]
        pub enum $ty {
            $(
                #[doc = $summary]
                #[inspect(value = $code, label = $label)]
                $variant,
            )+
            /// The characteristic is unknown or determined by the application.
            #[default]
            #[inspect(value = $unspecified, status = unspecified)]
            Unspecified,
            /// Reserved for future standardization. No characteristic is assigned by this edition.
            #[inspect($(value = $low,)+ $(range = $start..=$end,)+ label = "Reserved", status = reserved)]
            FutureReserved($reserved),
        }

        impl $ty {
            // Keep unchecked values private so callers cannot construct
            // a typed codec field that its checked reader would reject.
            const fn from_raw(value: u8) -> Self {
                match value {
                    $unspecified => Self::Unspecified,
                    $($code => Self::$variant,)+
                    $($low)|+ | $($start..=$end)|+ => Self::FutureReserved($reserved(value)),
                }
            }

            /// The checked codec constructors reject the isolated low reservations
            /// and retain future ranges. The table describes both as reserved.
            pub const fn from_u8_opt(value: u8) -> Option<Self> {
                match value {
                    $($low)|+ => None,
                    _ => Some(Self::from_raw(value)),
                }
            }

            pub fn try_from_u8(value: u8) -> WireCodecResult<Self> {
                Self::from_u8_opt(value).ok_or_else(|| {
                    WireCodecError::Malformed(format!("reserved code {value} in {}", $name))
                })
            }

            pub const fn as_u8(self) -> u8 {
                match self {
                    Self::Unspecified => $unspecified,
                    $(Self::$variant => $code,)+
                    Self::FutureReserved(code) => code.get(),
                }
            }
        }

        impl TryFrom<u8> for $ty {
            type Error = WireCodecError;
            fn try_from(value: u8) -> WireCodecResult<Self> { Self::try_from_u8(value) }
        }

        impl From<$ty> for u8 {
            fn from(value: $ty) -> Self { value.as_u8() }
        }
    };
}

cicp_codes! {
    CicpColorPrimaries, CicpReservedPrimaryCode, "ColourPrimaries shared by ISO/IEC 23001-8:2016 and H.273",
    "cicp.colour_primaries.v1", H273_V1, "8.1";
    unspecified 2;
    reserved [0, 3] [13..=21, 23..=255];
    1 => Bt709, "BT.709", "BT.709 and sRGB primaries with a D65 white point.";
    4 => Bt470M, "BT.470 M", "BT.470 System M primaries with Illuminant C.";
    5 => Bt470Bg, "BT.470 B/G", "BT.470 Systems B and G or 625-line BT.601 primaries.";
    6 => Bt601, "BT.601", "525-line BT.601 and SMPTE ST 170 primaries.";
    7 => Smpte240, "SMPTE ST 240", "SMPTE ST 240 primaries with a D65 white point.";
    8 => GenericFilm, "Film", "Generic film colour filters with Illuminant C.";
    9 => Bt2020, "BT.2020", "BT.2020 wide-gamut primaries with a D65 white point.";
    10 => Xyz, "XYZ", "SMPTE ST 428-1 primaries on the CIE XYZ axes.";
    11 => Smpte431, "DCI-P3", "P3 cinema primaries with the SMPTE RP 431-2 reference white.";
    12 => Smpte432, "Display P3", "P3 primaries with a D65 white point as in SMPTE EG 432-1.";
    22 => Ebu3213, "D65, CICP 22", "D65 white with red (0.630, 0.340), green (0.295, 0.605) and blue (0.155, 0.077).";
}

// These revisions assign successive prefixes of a previously reserved range.
// Generate a separate enum, reserved payload and table at each boundary. The
// exhaustive match in cicp_codes! checks that every edition covers all bytes.
macro_rules! cicp_editions {
    (reserved $low:tt; $($editions:tt)+) => {
        cicp_editions!(@extend $low {} $($editions)+);
    };
    (@extend $low:tt $prior:tt) => {};
    (@extend $low:tt { $($prior:tt)* }
        ($($definition:tt)+) reserved $range:tt { $($added:tt)* }
        $($next:tt)*
    ) => {
        cicp_codes! {
            $($definition)+;
            unspecified 2;
            reserved $low $range;
            $($prior)* $($added)*
        }
        cicp_editions!(@extend $low { $($prior)* $($added)* } $($next)*);
    };
}

cicp_editions! {
    reserved [0, 3];
    (CicpTransferCharacteristicsIso2016, CicpReservedTransferCodeIso2016,
     "ISO/IEC 23001-8:2016 TransferCharacteristics",
     "cicp.transfer_characteristics.iso_23001_8_2016", ISO_23001_8_2016, "7.2") reserved [18..=255] {
        1 => Bt709, "BT.709", "BT.709 opto-electronic transfer characteristic.";
        4 => Gamma22, "Gamma 2.2", "BT.470 System M with an assumed display gamma of 2.2.";
        5 => Gamma28, "Gamma 2.8", "BT.470 Systems B and G with an assumed display gamma of 2.8.";
        6 => Bt601, "BT.601", "BT.601 opto-electronic transfer for 525- and 625-line video.";
        7 => Smpte240, "SMPTE ST 240", "SMPTE ST 240 opto-electronic transfer characteristic.";
        8 => Linear, "Linear", "Signal values are linear in light intensity.";
        9 => Log100, "Log 100", "Logarithmic signal with a 100 to 1 intensity range.";
        10 => Log100Sqrt10, "Log 100√10", "Logarithmic signal with a 100√10 to 1 intensity range.";
        11 => Iec61966_2_4, "xvYCC", "IEC 61966-2-4 extended-gamut transfer characteristic.";
        12 => Bt1361, "BT.1361", "Extended-gamut transfer characteristic of BT.1361.";
        13 => Srgb, "sRGB / sYCC", "IEC 61966-2-1 transfer characteristic for sRGB or sYCC.";
        14 => Bt2020_10Bit, "BT.2020 10-bit", "BT.2020 transfer characteristic for a 10-bit system.";
        15 => Bt2020_12Bit, "BT.2020 12-bit", "BT.2020 transfer characteristic for a 12-bit system.";
        16 => Pq, "PQ (SMPTE 2084)", "Perceptual quantizer using the inverse SMPTE ST 2084 display transfer.";
        17 => Smpte428, "SMPTE ST 428-1", "Digital cinema transfer characteristic specified by SMPTE ST 428-1.";
    }
    (CicpTransferCharacteristics, CicpReservedTransferCode, "H.273 (2016) TransferCharacteristics",
     "cicp.transfer_characteristics.v1", H273_V1, "8.2") reserved [19..=255] {
        18 => Hlg, "HLG", "BT.2100 hybrid log-gamma transfer characteristic from ARIB STD-B67.";
    }
}

cicp_editions! {
    reserved [3];
    (CicpMatrixCoefficientsIso2016, CicpReservedMatrixCodeIso2016,
     "ISO/IEC 23001-8:2016 MatrixCoefficients",
     "cicp.matrix_coefficients.iso_23001_8_2016", ISO_23001_8_2016, "7.3") reserved [12..=255] {
        0 => Identity, "Identity", "Identity transform carrying GBR or YZX components without a luma/chroma conversion.";
        1 => Bt709, "BT.709", "BT.709 luma weights Kr = 0.2126 and Kb = 0.0722.";
        4 => Fcc, "FCC", "US FCC luma weights Kr = 0.30 and Kb = 0.11.";
        5 => Bt470Bg, "BT.470 B/G", "625-line BT.601 luma weights Kr = 0.299 and Kb = 0.114.";
        6 => Bt601, "BT.601", "525-line BT.601 luma weights Kr = 0.299 and Kb = 0.114.";
        7 => Smpte240, "SMPTE ST 240", "SMPTE ST 240 luma weights Kr = 0.212 and Kb = 0.087.";
        8 => YCgCo, "YCgCo", "Luma and two colour-difference components in the YCgCo family.";
        9 => Bt2020Ncl, "BT.2020 NCL", "BT.2020 non-constant luminance coding with Kr = 0.2627 and Kb = 0.0593.";
        10 => Bt2020Cl, "BT.2020 CL", "BT.2020 constant luminance coding with Kr = 0.2627 and Kb = 0.0593.";
        11 => Smpte2085, "SMPTE ST 2085", "SMPTE ST 2085 luma and colour-difference representation of XYZ.";
    }
    (CicpMatrixCoefficients, CicpReservedMatrixCode, "H.273 (2016) MatrixCoefficients",
     "cicp.matrix_coefficients.v1", H273_V1, "8.3") reserved [15..=255] {
        12 => ChromaticityDerivedNcl, "Chromaticity-derived NCL", "Non-constant luminance with coefficients derived from primary and white chromaticities.";
        13 => ChromaticityDerivedCl, "Chromaticity-derived CL", "Constant luminance with coefficients derived from primary and white chromaticities.";
        14 => ICtCp, "ICtCp", "BT.2100 intensity and two chromatic components derived from LMS signals.";
    }
    (CicpMatrixCoefficientsV4, CicpReservedMatrixCodeV4, "H.273 (2024) MatrixCoefficients",
     "cicp.matrix_coefficients.v4", H273_V4, "8.3") reserved [18..=255] {
        15 => IptC2, "IPT-C2", "IPT-C2 intensity and chromatic components derived from LMS signals.";
        16 => YCgCoRe, "YCgCo-Re", "Reversible YCgCo transform with RGB precision two bits below the coded luma depth.";
        17 => YCgCoRo, "YCgCo-Ro", "Reversible YCgCo transform with RGB precision one bit below the coded luma depth.";
    }
}

// Identical assignments can share the typed codes and rows. Each publication
// still needs its own table identity and clause, independent of parser policy.
macro_rules! same_assignments {
    ($ty:ident, $source:ident, $name:literal, $spec:ident, $clause:literal) => {
        #[doc = concat!("Code-point assignments from ", stringify!($spec), " §", $clause, ".")]
        pub struct $ty;
        impl InspectValues for $ty {
            const TABLE: &'static ValueTable = {
                static TABLE: ValueTable = ValueTable::new(
                    $name,
                    &[$spec.reference(RefRole::ValueTable, Some($clause))],
                    $source::TABLE.entries(),
                );
                &TABLE
            };
        }
    };
}

same_assignments!(
    CicpColorPrimariesIso2016,
    CicpColorPrimaries,
    "cicp.colour_primaries.iso_23001_8_2016",
    ISO_23001_8_2016,
    "7.1"
);
same_assignments!(
    CicpColorPrimariesV4,
    CicpColorPrimaries,
    "cicp.colour_primaries.v4",
    H273_V4,
    "8.1"
);
same_assignments!(
    CicpTransferCharacteristicsV4,
    CicpTransferCharacteristics,
    "cicp.transfer_characteristics.v4",
    H273_V4,
    "8.2"
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InspectLabel, ValueKey, ValueStatus};

    fn check<T>(
        preserve: fn(u8) -> T,
        spec: &'static Spec,
        clause: &'static str,
        low_reservations: &[u8],
        ranges: &[(u8, u8)],
    ) where
        T: InspectValues + InspectLabel + TryFrom<u8, Error = WireCodecError> + Into<u8>,
    {
        let table = T::TABLE;
        assert_eq!(
            table.refs,
            &[spec.reference(RefRole::ValueTable, Some(clause))]
        );
        assert!(table.lookup(256).is_none());
        assert!(table.lookup_text("1").is_none());
        for code in 0..=u8::MAX {
            let row = table.lookup(code.into()).unwrap();
            let range = ranges.iter().find(|&&(a, b)| (a..=b).contains(&code));
            let reserved = low_reservations.contains(&code);
            let status = if reserved || range.is_some() {
                ValueStatus::Reserved
            } else if code == 2 {
                ValueStatus::Unspecified
            } else {
                ValueStatus::Assigned
            };
            let key = match range {
                Some(&(a, b)) => ValueKey::Range(a.into(), b.into()),
                None => ValueKey::Exact(code.into()),
            };
            assert_eq!((row.key, row.status), (key, status));
            assert!(row.summary.is_some_and(|s| !s.is_empty()));
            let signalled = preserve(code);
            assert!(std::ptr::eq(signalled.value_info().unwrap(), row));
            assert_eq!(signalled.inspect_label().as_deref(), Some(row.label));
            assert_eq!(signalled.into(), code);
            let typed = T::try_from(code);
            assert_eq!(typed.is_err(), reserved, "{} {code}", table.name);
            if let Ok(value) = typed {
                assert!(std::ptr::eq(value.value_info().unwrap(), row));
                assert_eq!(value.inspect_label().as_deref(), Some(row.label));
                assert_eq!(value.into(), code);
            }
        }
    }

    #[test]
    fn code_tables_and_checked_conversions_cover_every_byte() {
        check(
            CicpColorPrimaries::from_raw,
            &H273_V1,
            "8.1",
            &[0, 3],
            &[(13, 21), (23, 255)],
        );
        let iso_primaries = CicpColorPrimariesIso2016::TABLE;
        assert_ne!(iso_primaries.name, CicpColorPrimaries::TABLE.name);
        assert_eq!(
            iso_primaries.refs,
            &[ISO_23001_8_2016.reference(RefRole::ValueTable, Some("7.1"))]
        );
        assert!(std::ptr::eq(
            iso_primaries.entries(),
            CicpColorPrimaries::TABLE.entries()
        ));
        check(
            CicpTransferCharacteristicsIso2016::from_raw,
            &ISO_23001_8_2016,
            "7.2",
            &[0, 3],
            &[(18, 255)],
        );
        check(
            CicpMatrixCoefficientsIso2016::from_raw,
            &ISO_23001_8_2016,
            "7.3",
            &[3],
            &[(12, 255)],
        );
        check(
            CicpTransferCharacteristics::from_raw,
            &H273_V1,
            "8.2",
            &[0, 3],
            &[(19, 255)],
        );
        check(
            CicpMatrixCoefficients::from_raw,
            &H273_V1,
            "8.3",
            &[3],
            &[(15, 255)],
        );
        check(
            CicpMatrixCoefficientsV4::from_raw,
            &H273_V4,
            "8.3",
            &[3],
            &[(18, 255)],
        );
        for (old, new) in [
            (CicpColorPrimaries::TABLE, CicpColorPrimariesV4::TABLE),
            (
                CicpTransferCharacteristics::TABLE,
                CicpTransferCharacteristicsV4::TABLE,
            ),
        ] {
            assert_ne!(old.name, new.name);
            assert_eq!(old.refs[0].clause, new.refs[0].clause);
            assert_eq!(new.refs[0].spec, &H273_V4);
            assert!(std::ptr::eq(old.entries(), new.entries()));
        }
    }

    #[test]
    fn matrix_codes_are_scoped_to_their_edition() {
        use CicpMatrixCoefficientsV4 as Matrix;
        assert_eq!(Matrix::from_u8_opt(0), Some(Matrix::Identity));
        assert_eq!(Matrix::from_u8_opt(2), Some(Matrix::Unspecified));
        assert_eq!(Matrix::from_u8_opt(3), None);
        assert_eq!(Matrix::from_u8_opt(14), Some(Matrix::ICtCp));
        for (code, expected, label) in [
            (15, Matrix::IptC2, "IPT-C2"),
            (16, Matrix::YCgCoRe, "YCgCo-Re"),
            (17, Matrix::YCgCoRo, "YCgCo-Ro"),
        ] {
            assert_eq!(Matrix::try_from(code).unwrap(), expected);
            assert_eq!(expected.value_info().unwrap().label, label);
            let previous = CicpMatrixCoefficients::try_from(code).unwrap();
            assert_eq!(previous.value_info().unwrap().status, ValueStatus::Reserved);
        }
        assert!(matches!(
            Matrix::from_u8_opt(18),
            Some(Matrix::FutureReserved(_))
        ));
        assert_eq!(
            CicpColorPrimaries::try_from(22).unwrap(),
            CicpColorPrimaries::Ebu3213
        );
        assert_eq!(
            CicpTransferCharacteristics::try_from(18).unwrap(),
            CicpTransferCharacteristics::Hlg
        );
    }
}
