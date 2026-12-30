//! AV2 Tables 6.16 and 6.17. Type codes can use the entire LEB128 domain.

use wire_codec::InspectLabel;

use crate::errors::{Av2CodecError, Av2CodecResult};

/// Application code reserved by AOMedia (6 through 15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReservedMetadataApplication(u8);

/// An application identified by external signalling (16 through 31).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExternalMetadataApplication(u8);

impl From<ReservedMetadataApplication> for u64 {
    fn from(v: ReservedMetadataApplication) -> Self {
        Self::from(v.0)
    }
}
impl From<ExternalMetadataApplication> for u64 {
    fn from(v: ExternalMetadataApplication) -> Self {
        Self::from(v.0)
    }
}

/// The intended receiver of a metadata group. Short metadata implies zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "av2.metadata_application_id", spec = media_standards::AV2, clause = "Table 6.16")]
pub enum Av2MetadataApplication {
    #[inspect(value = 0, label = "UNSPECIFIED", status = unspecified)]
    Unspecified,
    #[inspect(value = 1, label = "MOBILE_OR_TV")]
    MobileOrTv,
    #[inspect(value = 2, label = "MOBILE")]
    Mobile,
    #[inspect(value = 3, label = "TV")]
    Tv,
    #[inspect(value = 4, label = "HMD")]
    Hmd,
    #[inspect(value = 5, label = "WEARABLE")]
    Wearable,
    #[inspect(range = 6..=15, status = reserved)]
    Reserved(ReservedMetadataApplication),
    #[inspect(range = 16..=31, label = "Externally defined", status = dynamic)]
    External(ExternalMetadataApplication),
}

impl TryFrom<u8> for Av2MetadataApplication {
    type Error = Av2CodecError;
    fn try_from(v: u8) -> Av2CodecResult<Self> {
        Ok(match v {
            0 => Self::Unspecified,
            1 => Self::MobileOrTv,
            2 => Self::Mobile,
            3 => Self::Tv,
            4 => Self::Hmd,
            5 => Self::Wearable,
            6..=15 => Self::Reserved(ReservedMetadataApplication(v)),
            16..=31 => Self::External(ExternalMetadataApplication(v)),
            _ => return Err(Av2CodecError::invalid("metadata_application_id", v)),
        })
    }
}

impl Av2MetadataApplication {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Unspecified => 0,
            Self::MobileOrTv => 1,
            Self::Mobile => 2,
            Self::Tv => 3,
            Self::Hmd => 4,
            Self::Wearable => 5,
            Self::Reserved(code) => code.0,
            Self::External(code) => code.0,
        }
    }
}

impl From<Av2MetadataApplication> for u8 {
    fn from(v: Av2MetadataApplication) -> Self {
        v.as_u8()
    }
}

/// §6.2.2 classification. The actual coverage of a unit also depends on
/// its header, the selected operating point and the sequence dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Av2MetadataLayerSpecificity {
    LayerSpecific,
    NotLayerSpecific,
    PayloadSpecific,
    Reserved,
}

/// Unassigned metadata type. Zero and values above ten are preserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReservedMetadataType(u32);

impl From<ReservedMetadataType> for u64 {
    fn from(v: ReservedMetadataType) -> Self {
        Self::from(v.0)
    }
}

macro_rules! metadata_types {
    ($($code:tt => $variant:ident, $label:tt, $specificity:ident;)+) => {
        /// Type of an AV2 metadata unit, including a cancellation with no payload.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = "av2.metadata_type", spec = media_standards::AV2, clause = "Table 6.17")]
        pub enum Av2MetadataType {
            $(
                #[doc = $label]
                #[inspect(value = $code, label = $label)]
                $variant,
            )+
            #[inspect(value = 0, range = 11..=4_294_967_295, status = reserved)]
            Reserved(ReservedMetadataType),
        }

        impl From<u32> for Av2MetadataType {
            fn from(v: u32) -> Self {
                match v {
                    $($code => Self::$variant,)+
                    _ => Self::Reserved(ReservedMetadataType(v)),
                }
            }
        }

        impl Av2MetadataType {
            pub const fn as_u32(self) -> u32 {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Reserved(v) => v.0,
                }
            }

            pub const fn layer_specificity(self) -> Av2MetadataLayerSpecificity {
                match self {
                    $(Self::$variant => Av2MetadataLayerSpecificity::$specificity,)+
                    Self::Reserved(_) => Av2MetadataLayerSpecificity::Reserved,
                }
            }
        }
    };
}

metadata_types! {
    1 => HdrCll, "METADATA_TYPE_HDR_CLL", NotLayerSpecific;
    2 => HdrMdcv, "METADATA_TYPE_HDR_MDCV", NotLayerSpecific;
    3 => ItutT35, "METADATA_TYPE_ITUT_T35", PayloadSpecific;
    4 => Timecode, "METADATA_TYPE_TIMECODE", LayerSpecific;
    5 => DecodedFrameHash, "METADATA_TYPE_DECODED_FRAME_HASH", LayerSpecific;
    6 => BandingHints, "METADATA_TYPE_BANDING_HINTS", LayerSpecific;
    7 => IccProfile, "METADATA_TYPE_ICC_PROFILE", NotLayerSpecific;
    8 => ScanType, "METADATA_TYPE_SCAN_TYPE", NotLayerSpecific;
    9 => TemporalPointInfo, "METADATA_TYPE_TEMPORAL_POINT_INFO", LayerSpecific;
    10 => UserDataUnregistered, "METADATA_TYPE_USER_DATA_UNREGISTERED", PayloadSpecific;
}

impl From<Av2MetadataType> for u32 {
    fn from(v: Av2MetadataType) -> Self {
        v.as_u32()
    }
}
