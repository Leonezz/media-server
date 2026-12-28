//! AV1 v1.0.0 §§5.3.1, 6.4.1. A selection is an index in the current
//! sequence. Its layer mask must be resolved again after a sequence change.
use wire_codec::InspectLabel;

use super::{Av1OperatingPoint, Av1SequenceHeader, Av1SequenceTools};
use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1ObuExtensionHeader, Av1ObuHeader, Av1ObuType, Av1SpatialId, Av1TemporalId},
};

/// A five-bit index. Use [`Av1SequenceHeader::select_operating_point`] to
/// check membership in a particular sequence before consuming its frames.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av1OperatingPointIndex(u8);

impl Av1OperatingPointIndex {
    pub const FIRST: Self = Self(0);
    pub(super) const BITS: u32 = 5;
    pub(super) const MAX: u8 = (1 << Self::BITS) - 1;

    pub fn try_new(index: u8) -> Av1CodecResult<Self> {
        if index > Self::MAX {
            return Err(Av1CodecError::InvalidOperatingPointIndex(index));
        }
        Ok(Self(index))
    }

    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Av1OperatingPointIndex {
    type Error = Av1CodecError;

    fn try_from(value: u8) -> Av1CodecResult<Self> {
        Self::try_new(value)
    }
}

impl From<Av1OperatingPointIndex> for u8 {
    fn from(value: Av1OperatingPointIndex) -> Self {
        value.get()
    }
}

/// Twelve-bit `operating_point_idc`. Zero disables OBU filtering.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av1OperatingPointIdc(u16);

impl Av1OperatingPointIdc {
    pub const ALL: Self = Self(0);
    const TEMPORAL_LAYERS: u8 = 8;
    const SPATIAL_LAYERS: u8 = 4;
    pub(super) const BITS: u32 = (Self::TEMPORAL_LAYERS + Self::SPATIAL_LAYERS) as u32;

    pub fn try_new(mask: u16) -> Av1CodecResult<Self> {
        if mask >= 1 << Self::BITS {
            return Err(Av1CodecError::InvalidOperatingPointIdc(mask));
        }
        Ok(Self(mask))
    }

    pub const fn get(self) -> u16 {
        self.0
    }

    fn temporal(self, id: Av1TemporalId) -> bool {
        self == Self::ALL || self.0 & (1 << id.get()) != 0
    }

    fn spatial(self, id: Av1SpatialId) -> bool {
        self == Self::ALL || self.0 & (1 << (Self::TEMPORAL_LAYERS + id.get())) != 0
    }

    /// IDs accepted by the filter. An unrestricted mask accepts every ID
    /// without asserting that the corresponding layers exist in the stream.
    pub fn temporal_layers(self) -> impl Iterator<Item = Av1TemporalId> {
        (0..Self::TEMPORAL_LAYERS)
            .map(Av1TemporalId::from_3bits)
            .filter(move |&id| self.temporal(id))
    }

    /// Spatial IDs accepted by the filter, in increasing order.
    pub fn spatial_layers(self) -> impl Iterator<Item = Av1SpatialId> {
        (0..Self::SPATIAL_LAYERS)
            .map(Av1SpatialId::from_2bits)
            .filter(move |&id| self.spatial(id))
    }

    pub fn covers_layer(self, layer: Av1ObuExtensionHeader) -> bool {
        self.temporal(layer.temporal_id) && self.spatial(layer.spatial_id)
    }

    /// AV1 §5.3.1 filters only extended OBUs other than sequence headers
    /// and temporal delimiters. An absent extension is not a layer-0 filter.
    pub fn includes_obu(self, header: &Av1ObuHeader) -> bool {
        matches!(
            header.obu_type,
            Av1ObuType::SequenceHeader | Av1ObuType::TemporalDelimiter
        ) || header
            .extension
            .is_none_or(|layer| self.covers_layer(layer))
    }
}

impl InspectLabel for Av1OperatingPointIdc {}

impl TryFrom<u16> for Av1OperatingPointIdc {
    type Error = Av1CodecError;

    fn try_from(value: u16) -> Av1CodecResult<Self> {
        Self::try_new(value)
    }
}

impl From<Av1OperatingPointIdc> for u16 {
    fn from(value: Av1OperatingPointIdc) -> Self {
        value.get()
    }
}

impl Av1SequenceHeader {
    pub fn select_operating_point(
        &self,
        index: Av1OperatingPointIndex,
    ) -> Av1CodecResult<Av1OperatingPoint> {
        self.operating_points().nth(usize::from(index.get())).ok_or(
            Av1CodecError::UndeclaredOperatingPoint {
                index: index.get(),
                declared: 1 + self.tools.additional_operating_points.len(),
            },
        )
    }
}

impl Av1SequenceTools {
    /// AV1 §6.4.1 forbids signalling the same mask twice. The number of
    /// earlier entries is bounded by the five-bit count in both directions.
    pub(super) fn check_distinct_idc(
        &self,
        index: usize,
        idc: Av1OperatingPointIdc,
    ) -> Av1CodecResult<()> {
        if index > 0
            && (self.operating_point_idc_0 == idc
                || self
                    .additional_operating_points
                    .iter()
                    .take(index - 1)
                    .any(|op| op.idc == idc))
        {
            return Err(Av1CodecError::DuplicateOperatingPointIdc {
                index,
                mask: idc.get(),
            });
        }
        Ok(())
    }
}
