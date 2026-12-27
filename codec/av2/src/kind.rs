//! AV2 §6.2.2 Table 6.1 and §5.2.1 OBU classifications.

use wire_codec::InspectLabel;

use crate::errors::{Av2CodecError, Av2CodecResult};

/// A preserved, unassigned five-bit code. Only the table below can construct it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReservedObuType(u8);

impl From<ReservedObuType> for u64 {
    fn from(code: ReservedObuType) -> Self {
        Self::from(code.0)
    }
}

macro_rules! obu_types {
    ($($code:tt => $variant:ident, $name:tt;)+) => {
        /// Five-bit AV2 OBU type, including codes a decoder must ignore.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = "av2.obu_type", spec = media_standards::AV2, clause = "6.2.2")]
        pub enum Av2ObuType {
            $(
                #[doc = $name]
                #[inspect(value = $code, label = $name)]
                $variant,
            )+
            /// Reserved for future use by AOMedia.
            #[inspect(value = 0, range = 26..=31, status = reserved)]
            Reserved(ReservedObuType),
        }

        impl TryFrom<u8> for Av2ObuType {
            type Error = Av2CodecError;
            fn try_from(value: u8) -> Av2CodecResult<Self> {
                match value {
                    $($code => Ok(Self::$variant),)+
                    0 | 26..=31 => Ok(Self::Reserved(ReservedObuType(value))),
                    _ => Err(Av2CodecError::invalid("obu_type", value)),
                }
            }
        }

        impl Av2ObuType {
            pub const fn as_u8(self) -> u8 {
                match self {
                    $(Self::$variant => $code,)+
                    Self::Reserved(value) => value.0,
                }
            }

            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                    Self::Reserved(_) => "OBU_RESERVED",
                }
            }
        }
    };
}

obu_types! {
    1 => SequenceHeader, "OBU_SEQUENCE_HEADER";
    2 => TemporalDelimiter, "OBU_TEMPORAL_DELIMITER";
    3 => MultiFrameHeader, "OBU_MULTI_FRAME_HEADER";
    4 => ClosedLoopKey, "OBU_CLOSED_LOOP_KEY";
    5 => OpenLoopKey, "OBU_OPEN_LOOP_KEY";
    6 => LeadingTileGroup, "OBU_LEADING_TILE_GROUP";
    7 => RegularTileGroup, "OBU_REGULAR_TILE_GROUP";
    8 => MetadataShort, "OBU_METADATA_SHORT";
    9 => MetadataGroup, "OBU_METADATA_GROUP";
    10 => Switch, "OBU_SWITCH";
    11 => LeadingSef, "OBU_LEADING_SEF";
    12 => RegularSef, "OBU_REGULAR_SEF";
    13 => LeadingTip, "OBU_LEADING_TIP";
    14 => RegularTip, "OBU_REGULAR_TIP";
    15 => BufferRemovalTiming, "OBU_BUFFER_REMOVAL_TIMING";
    16 => LayerConfigurationRecord, "OBU_LAYER_CONFIGURATION_RECORD";
    17 => AtlasSegment, "OBU_ATLAS_SEGMENT";
    18 => OperatingPointSet, "OBU_OPERATING_POINT_SET";
    19 => BridgeFrame, "OBU_BRIDGE_FRAME";
    20 => Msdo, "OBU_MSDO";
    21 => RasFrame, "OBU_RAS_FRAME";
    22 => QuantizationMatrix, "OBU_QUANTIZATION_MATRIX";
    23 => FilmGrain, "OBU_FILM_GRAIN";
    24 => ContentInterpretation, "OBU_CONTENT_INTERPRETATION";
    25 => Padding, "OBU_PADDING";
}

impl From<Av2ObuType> for u8 {
    fn from(kind: Av2ObuType) -> Self {
        kind.as_u8()
    }
}

impl Av2ObuType {
    pub const fn is_tile_group(self) -> bool {
        matches!(
            self,
            Self::LeadingTileGroup
                | Self::RegularTileGroup
                | Self::ClosedLoopKey
                | Self::OpenLoopKey
                | Self::Switch
                | Self::RasFrame
        )
    }

    pub const fn is_sef(self) -> bool {
        matches!(self, Self::LeadingSef | Self::RegularSef)
    }

    pub const fn is_tip_frame(self) -> bool {
        matches!(self, Self::LeadingTip | Self::RegularTip)
    }

    /// Carries frame syntax, possibly a continuation tile group of a previous frame.
    pub const fn is_frame(self) -> bool {
        self.is_tile_group()
            || self.is_sef()
            || self.is_tip_frame()
            || matches!(self, Self::BridgeFrame)
    }

    pub const fn is_extensible(self) -> bool {
        matches!(
            self,
            Self::SequenceHeader
                | Self::MultiFrameHeader
                | Self::LayerConfigurationRecord
                | Self::ContentInterpretation
                | Self::OperatingPointSet
                | Self::AtlasSegment
        )
    }

    pub(crate) const fn requires_global(self) -> bool {
        matches!(self, Self::Msdo | Self::TemporalDelimiter)
    }

    pub(crate) const fn allows_global(self) -> bool {
        self.requires_global()
            || matches!(
                self,
                Self::BufferRemovalTiming
                    | Self::MetadataShort
                    | Self::MetadataGroup
                    | Self::LayerConfigurationRecord
                    | Self::AtlasSegment
                    | Self::OperatingPointSet
                    | Self::Padding
            )
    }

    pub(crate) const fn requires_base_layer(self) -> bool {
        matches!(
            self,
            Self::SequenceHeader
                | Self::TemporalDelimiter
                | Self::LayerConfigurationRecord
                | Self::OperatingPointSet
                | Self::AtlasSegment
        )
    }

    pub(crate) const fn requires_base_temporal(self) -> bool {
        self.requires_base_layer()
            || self.requires_global()
            || matches!(
                self,
                Self::ClosedLoopKey | Self::OpenLoopKey | Self::Switch | Self::RasFrame
            )
    }
}
