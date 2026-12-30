//! AV2 Tables A.1, A.7, 6.2, 6.3 and metadata codes (§6.16.3). Profile and level reservations are
//! preserved for inspection. Chroma and bit depth have normative upper bounds.

use crate::errors::{Av2CodecError, Av2CodecResult};
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, InspectValues, ScopeSpec, ValueInfo, ValueTable,
};

/// AV2 §4.11.10 requires a terminating zero within 32 unary decisions.
pub(crate) const MAX_RG_PREFIX_BITS: u32 = 32;

/// Read rg(N) for colour selectors (N = 2) and removal times (N = 4).
/// Keep the caller's field descriptors, labels and units on the wire tree.
pub(crate) fn rice_golomb<const N: u32>(
    b: &mut impl BitCursor,
    prefix: ScopeSpec,
    rg_bit: FieldSpec,
    remainder: FieldSpec,
) -> Av2CodecResult<u16> {
    const { assert!(N <= u16::BITS - MAX_RG_PREFIX_BITS.ilog2()) };
    let mut quotient = 0;
    while b.scope_indexed(prefix, quotient, |b| {
        b.try_map_bit(rg_bit, |more| {
            if more && quotient + 1 == MAX_RG_PREFIX_BITS {
                return Err(Av2CodecError::invalid("rg_bit", more));
            }
            Ok(more)
        })
    })? {
        quotient += 1;
    }
    Ok(((quotient as u16) << N) | b.u16_bits(remainder, N)?)
}

wire_codec::value_table! {
    pub(crate) Av2Tier, "av2.tier", media_standards::AV2, "6.4.1",
    [
        (Exact(0), Assigned, "Main", "Main tier limits apply at the indicated level."),
        (Exact(1), Assigned, "High", "High tier limits apply at the indicated level."),
    ]
}

// A single row defines the wire value, display label and checked conversions.
macro_rules! byte_codes {
    (
        $ty:ident, $field:tt, $table:tt, $clause:tt,
        { $($code:tt => $variant:ident, $label:tt $(, $status:ident)?;)+ }
        $(reserved $reserved:ident, $low:tt..=$high:tt;)?
    ) => {
        $(
            /// Validated reservation in this table.
            #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
            pub struct $reserved(u8);

            impl From<$reserved> for u64 {
                fn from(code: $reserved) -> Self { Self::from(code.0) }
            }
        )?

        #[doc = $field]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = $table, spec = media_standards::AV2, clause = $clause)]
        pub enum $ty {
            $(
                #[inspect(value = $code, label = $label $(, status = $status)?)]
                $variant,
            )+
            $(
                #[inspect(range = $low..=$high, status = reserved)]
                Reserved($reserved),
            )?
        }

        byte_codes!(@conversions $ty, $field, { $($code => $variant;)+ }
            $(reserved $reserved, $low..=$high;)?);
    };
    (
        @conversions $ty:ident, $field:tt, { $($code:tt => $variant:ident;)+ }
        $(reserved $reserved:ident, $low:tt..=$high:tt;)?
    ) => {
        impl TryFrom<u8> for $ty {
            type Error = Av2CodecError;
            fn try_from(value: u8) -> Av2CodecResult<Self> {
                match u16::from(value) {
                    $($code => Ok(Self::$variant),)+
                    $($low..=$high => Ok(Self::Reserved($reserved(value))),)?
                    _ => Err(Av2CodecError::invalid($field, value)),
                }
            }
        }

        impl $ty {
            pub const fn as_u8(self) -> u8 {
                match self {
                    $(Self::$variant => $code,)+
                    $(Self::Reserved($reserved(code)) => code,)?
                }
            }
        }

        impl From<$ty> for u8 {
            fn from(value: $ty) -> Self { value.as_u8() }
        }
    };
}

pub(crate) use byte_codes;

byte_codes! {
    Av2Profile, "seq_profile_idc", "av2.profile", "Annex A.2", {
        0 => Main420Ip0, "Main_420_10_IP0";
        1 => Main420Ip1, "Main_420_10_IP1";
        2 => Main420Ip2, "Main_420_10_IP2";
        3 => Main422Ip1, "Main_422_10_IP1";
        4 => Main444Ip1, "Main_444_10_IP1";
        31 => Configurable, "Configurable";
    }
    reserved ReservedProfile, 5..=30;
}

byte_codes! {
    Av2Level, "seq_level_idx", "av2.level", "Annex A.4", {
        0 => Level20, "2.0";
        1 => Level21, "2.1";
        2 => Level30, "3.0";
        3 => Level31, "3.1";
        4 => Level40, "4.0";
        5 => Level41, "4.1";
        6 => Level50, "5.0";
        7 => Level51, "5.1";
        8 => Level52, "5.2";
        9 => Level53, "5.3";
        10 => Level60, "6.0";
        11 => Level61, "6.1";
        12 => Level62, "6.2";
        13 => Level63, "6.3";
        14 => Level70, "7.0";
        15 => Level71, "7.1";
        16 => Level72, "7.2";
        17 => Level73, "7.3";
        18 => Level80, "8.0";
        19 => Level81, "8.1";
        20 => Level82, "8.2";
        21 => Level83, "8.3";
        31 => MaximumParameters, "Maximum parameters";
    }
    reserved ReservedLevel, 22..=30;
}

byte_codes! {
    Av2ChromaFormat, "chroma_format_idc", "av2.chroma_format_idc", "6.4.1", {
        0 => Yuv420, "CHROMA_FORMAT_420";
        1 => Monochrome, "CHROMA_FORMAT_400";
        2 => Yuv444, "CHROMA_FORMAT_444";
        3 => Yuv422, "CHROMA_FORMAT_422";
    }
}

/// Only the two conforming UVLC codes have a decoded bit depth. The wire
/// table also describes reserved values which cannot inhabit this enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Av2BitDepth {
    Ten,
    Eight,
}

byte_codes!(@conversions Av2BitDepth, "bit_depth_idc", { 0 => Ten; 1 => Eight; });

impl InspectValues for Av2BitDepth {
    const TABLE: &'static ValueTable = {
        // §4.11.3 excludes the all-ones saturation value from the UVLC domain.
        const MAX_UVLC: u64 = u32::MAX as u64 - 1;
        wire_codec::value_table! {
            Codes, "av2.bit_depth_idc", media_standards::AV2, "6.4.1",
            [
                (Exact(Av2BitDepth::Ten.as_u8() as u64), Assigned, "10 bit", "Ten bits per sample."),
                (Exact(Av2BitDepth::Eight.as_u8() as u64), Assigned, "8 bit", "Eight bits per sample."),
                (Range(Av2BitDepth::Eight.as_u8() as u64 + 1, MAX_UVLC), Reserved, "Reserved", "Reserved for future use by AOMedia."),
            ]
        }
        Codes::TABLE
    };
}

impl InspectLabel for Av2BitDepth {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.as_u8()))
    }

    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.value_info().map(|info| info.label.into())
    }
}

impl Av2Profile {
    /// Tables A.1 and A.3 limit the number of embedded layers, which may use sparse IDs.
    pub(crate) const fn allows_embedded_layers(self, count: u8) -> bool {
        match self {
            Self::Main420Ip0 => count == 1,
            Self::Main420Ip1 | Self::Main422Ip1 | Self::Main444Ip1 => count <= 2,
            Self::Main420Ip2 => count <= 3,
            Self::Configurable | Self::Reserved(_) => true,
        }
    }

    pub(crate) const fn allows_chroma(self, format: Av2ChromaFormat) -> bool {
        match format {
            Av2ChromaFormat::Monochrome | Av2ChromaFormat::Yuv420 => true,
            Av2ChromaFormat::Yuv422 => matches!(
                self,
                Self::Main422Ip1 | Self::Configurable | Self::Reserved(_)
            ),
            Av2ChromaFormat::Yuv444 => matches!(
                self,
                Self::Main444Ip1 | Self::Configurable | Self::Reserved(_)
            ),
        }
    }
}

impl Av2BitDepth {
    pub const fn bits(self) -> u8 {
        match self {
            Self::Eight => 8,
            Self::Ten => 10,
        }
    }
}

byte_codes! {
    Av2MetadataNecessity, "metadata_necessity_idc", "av2.metadata_necessity", "6.16.3", {
        0 => Undefined, "UNDEFINED", unspecified;
        1 => Necessary, "NECESSARY";
        2 => Advisory, "ADVISORY";
        3 => Mixed, "MIXED";
    }
}

byte_codes! {
    Av2MetadataLayer, "muh_layer_idc", "av2.metadata_layer", "6.16.3", {
        0 => Unspecified, "LAYER_UNSPECIFIED", unspecified;
        1 => Global, "LAYER_GLOBAL";
        2 => Current, "LAYER_CURRENT";
        3 => Values, "LAYER_VALUES";
    }
    reserved ReservedMetadataLayer, 4..=7;
}

byte_codes! {
    Av2MetadataPersistence, "muh_persistence_idc", "av2.metadata_persistence", "6.16.3", {
        0 => Global, "GLOBAL_PERSISTENCE";
        1 => Basic, "BASIC_PERSISTENCE";
        2 => None, "NO_PERSISTENCE";
        3 => Enhanced, "ENHANCED_PERSISTENCE";
    }
    reserved ReservedMetadataPersistence, 4..=7;
}
