//! AV1 §§5.8.5–6 and 6.7.5–6. All repeated fields have bounded
//! fixed-width counts, including the optional, possibly empty temporal group.
use wire_codec::{BitCursor, InspectLabel, WireSchema};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1SpatialId, Av1TemporalId},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedScalabilityMode(u8);

impl From<ReservedScalabilityMode> for u64 {
    fn from(code: ReservedScalabilityMode) -> Self {
        code.0.into()
    }
}

// Keep the syntax labels and both directions of the §6.7.5 code table together.
macro_rules! scalability_modes {
    ($($code:tt => $mode:ident, $label:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
        #[inspect(table = "av1.scalability_mode_idc", spec = media_standards::AV1, clause = "6.7.5")]
        pub enum ScalabilityMode {
            $(#[inspect(value = $code, label = $label)] $mode,)*
            #[inspect(range = 29..=255, status = reserved)]
            Reserved(ReservedScalabilityMode),
        }

        impl From<u8> for ScalabilityMode {
            fn from(code: u8) -> Self {
                match code {
                    $($code => Self::$mode,)*
                    29..=255 => Self::Reserved(ReservedScalabilityMode(code)),
                }
            }
        }

        impl From<ScalabilityMode> for u8 {
            fn from(mode: ScalabilityMode) -> Self {
                match mode {
                    $(ScalabilityMode::$mode => $code,)*
                    ScalabilityMode::Reserved(code) => code.0,
                }
            }
        }
    };
}

scalability_modes! {
    0 => L1T2, "SCALABILITY_L1T2",
    1 => L1T3, "SCALABILITY_L1T3",
    2 => L2T1, "SCALABILITY_L2T1",
    3 => L2T2, "SCALABILITY_L2T2",
    4 => L2T3, "SCALABILITY_L2T3",
    5 => S2T1, "SCALABILITY_S2T1",
    6 => S2T2, "SCALABILITY_S2T2",
    7 => S2T3, "SCALABILITY_S2T3",
    8 => L2T1h, "SCALABILITY_L2T1h",
    9 => L2T2h, "SCALABILITY_L2T2h",
    10 => L2T3h, "SCALABILITY_L2T3h",
    11 => S2T1h, "SCALABILITY_S2T1h",
    12 => S2T2h, "SCALABILITY_S2T2h",
    13 => S2T3h, "SCALABILITY_S2T3h",
    14 => Explicit, "SCALABILITY_SS",
    15 => L3T1, "SCALABILITY_L3T1",
    16 => L3T2, "SCALABILITY_L3T2",
    17 => L3T3, "SCALABILITY_L3T3",
    18 => S3T1, "SCALABILITY_S3T1",
    19 => S3T2, "SCALABILITY_S3T2",
    20 => S3T3, "SCALABILITY_S3T3",
    21 => L3T2Key, "SCALABILITY_L3T2_KEY",
    22 => L3T3Key, "SCALABILITY_L3T3_KEY",
    23 => L4T5Key, "SCALABILITY_L4T5_KEY",
    24 => L4T7Key, "SCALABILITY_L4T7_KEY",
    25 => L3T2KeyShift, "SCALABILITY_L3T2_KEY_SHIFT",
    26 => L3T3KeyShift, "SCALABILITY_L3T3_KEY_SHIFT",
    27 => L4T5KeyShift, "SCALABILITY_L4T5_KEY_SHIFT",
    28 => L4T7KeyShift, "SCALABILITY_L4T7_KEY_SHIFT",
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_scalability", spec = media_standards::AV1, syntax = "5.8.5", semantics = "6.7.5")]
pub struct Scalability {
    /// Predefined layering mode or the explicit structure indicator.
    #[wire(values = ScalabilityMode)]
    scalability_mode_idc: ScalabilityMode,
    /// Present only for SCALABILITY_SS.
    scalability_structure: Option<ScalabilityStructure>,
}

impl Scalability {
    pub fn mode(&self) -> ScalabilityMode {
        self.scalability_mode_idc
    }

    pub fn structure(&self) -> Option<&ScalabilityStructure> {
        self.scalability_structure.as_ref()
    }

    pub(super) fn read(b: &mut impl BitCursor) -> Av1CodecResult<Self> {
        let f = Self::F;
        let scalability_mode_idc = b.try_map_bits(f.scalability_mode_idc, 8, |value| {
            Ok::<_, Av1CodecError>(ScalabilityMode::from(value as u8))
        })?;
        let scalability_structure = (scalability_mode_idc == ScalabilityMode::Explicit)
            .then(|| b.scope(f.scalability_structure, ScalabilityStructure::read))
            .transpose()?;
        Ok(Self {
            scalability_mode_idc,
            scalability_structure,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "spatial_layer_dimensions", spec = media_standards::AV1, syntax = "5.8.6", semantics = "6.7.6")]
pub struct SpatialDimensions {
    /// Maximum frame width of this spatial layer.
    #[wire(unit = "px")]
    pub spatial_layer_max_width: u16,
    /// Maximum frame height of this spatial layer.
    #[wire(unit = "px")]
    pub spatial_layer_max_height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
pub enum SpatialDependency {
    /// No reference in this temporal unit.
    Independent,
    /// Spatial layer of a reference frame in this temporal unit.
    Reference(Av1SpatialId),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "temporal_group_entry", spec = media_standards::AV1, syntax = "5.8.6", semantics = "6.7.6")]
#[wire_transient(
    temporal_group_ref_cnt,
    doc = "Number of picture distances for this entry."
)]
#[wire_scope(reference, doc = "Indexed temporal reference picture.")]
pub struct TemporalGroupEntry {
    /// Temporal layer of this picture in the repeating group.
    pub temporal_group_temporal_id: Av1TemporalId,
    /// Higher temporal layers can be added at this picture.
    pub temporal_group_temporal_switching_up_point_flag: bool,
    /// Higher spatial layers can be added at this picture.
    pub temporal_group_spatial_switching_up_point_flag: bool,
    /// Distances to reference pictures in the same spatial layer.
    #[wire(unit = "frames")]
    temporal_group_ref_pic_diff: Vec<u8>,
}

impl TemporalGroupEntry {
    /// Up to seven distances, as signalled by temporal_group_ref_cnt.
    pub fn reference_distances(&self) -> &[u8] {
        &self.temporal_group_ref_pic_diff
    }

    fn read(b: &mut impl BitCursor, index: u8) -> Av1CodecResult<Self> {
        let f = Self::F;
        let temporal_group_temporal_id =
            b.try_map_bits(f.temporal_group_temporal_id, 3, |value| {
                if index == 0 && value != 0 {
                    return Err(Av1CodecError::InvalidMetadataField {
                        field: "temporal_group_temporal_id",
                        value,
                    });
                }
                Ok(Av1TemporalId::from_3bits(value as u8))
            })?;
        let temporal_group_temporal_switching_up_point_flag =
            b.bit(f.temporal_group_temporal_switching_up_point_flag)?;
        let temporal_group_spatial_switching_up_point_flag =
            b.bit(f.temporal_group_spatial_switching_up_point_flag)?;
        let count = b.u8_bits(f.temporal_group_ref_cnt, 3)?;
        let mut temporal_group_ref_pic_diff = Vec::with_capacity(count.into());
        for j in 0..count {
            temporal_group_ref_pic_diff.push(b.scope_indexed(f.reference, j.into(), |b| {
                b.u8_bits(f.temporal_group_ref_pic_diff, 8)
            })?);
        }
        Ok(Self {
            temporal_group_temporal_id,
            temporal_group_temporal_switching_up_point_flag,
            temporal_group_spatial_switching_up_point_flag,
            temporal_group_ref_pic_diff,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "scalability_structure", spec = media_standards::AV1, syntax = "5.8.6", semantics = "6.7.6")]
#[wire_transient(
    spatial_layer_dimensions_present_flag,
    doc = "Dimensions follow for each spatial layer."
)]
#[wire_transient(
    spatial_layer_description_present_flag,
    doc = "Reference IDs follow for each spatial layer."
)]
#[wire_transient(
    temporal_group_description_present_flag,
    doc = "A temporal group size and its entries follow."
)]
#[wire_transient(scalability_structure_reserved_3bits, doc = "Reserved zero bits.")]
#[wire_transient(
    temporal_group_size,
    doc = "Number of pictures in the repeating temporal group."
)]
#[wire_scope(spatial_layer_description, doc = "Indexed inter-layer dependency.")]
pub struct ScalabilityStructure {
    /// The layer count is signalled even when both spatial arrays are absent.
    spatial_layers_cnt_minus_1: u8,
    /// Maximum frame sizes, in spatial ID order.
    spatial_layer_dimensions: Option<Vec<SpatialDimensions>>,
    /// Dependencies, in spatial ID order. ID 255 signals independence.
    spatial_layer_ref_id: Option<Vec<SpatialDependency>>,
    /// Presence and an explicitly signalled size of zero are distinct.
    temporal_group: Option<Vec<TemporalGroupEntry>>,
}

impl ScalabilityStructure {
    pub fn spatial_layers(&self) -> u8 {
        self.spatial_layers_cnt_minus_1 + 1
    }

    pub fn dimensions(&self) -> Option<&[SpatialDimensions]> {
        self.spatial_layer_dimensions.as_deref()
    }

    pub fn dependencies(&self) -> Option<&[SpatialDependency]> {
        self.spatial_layer_ref_id.as_deref()
    }

    pub fn temporal_group(&self) -> Option<&[TemporalGroupEntry]> {
        self.temporal_group.as_deref()
    }

    fn read(b: &mut impl BitCursor) -> Av1CodecResult<Self> {
        let f = Self::F;
        let spatial_layers_cnt_minus_1 = b.u8_bits(f.spatial_layers_cnt_minus_1, 2)?;
        let dimensions = b.bit(f.spatial_layer_dimensions_present_flag)?;
        let descriptions = b.bit(f.spatial_layer_description_present_flag)?;
        let temporal = b.bit(f.temporal_group_description_present_flag)?;
        // §6.7.6 requires encoders to write zero and decoders to ignore
        // these bits. Keep their physical value in the inspection tree.
        b.u8_bits(f.scalability_structure_reserved_3bits, 3)?;
        let count = spatial_layers_cnt_minus_1 + 1;
        let mut spatial_layer_dimensions = dimensions.then(|| Vec::with_capacity(count.into()));
        if let Some(sizes) = &mut spatial_layer_dimensions {
            let d = SpatialDimensions::F;
            for i in 0..count {
                sizes.push(b.scope_indexed(f.spatial_layer_dimensions, i.into(), |b| {
                    Ok::<_, Av1CodecError>(SpatialDimensions {
                        spatial_layer_max_width: b.u16_bits(d.spatial_layer_max_width, 16)?,
                        spatial_layer_max_height: b.u16_bits(d.spatial_layer_max_height, 16)?,
                    })
                })?);
            }
        }
        let mut spatial_layer_ref_id = descriptions.then(|| Vec::with_capacity(count.into()));
        if let Some(references) = &mut spatial_layer_ref_id {
            const NO_REFERENCE: u64 = 255;
            for i in 0..count {
                references.push(b.scope_indexed(f.spatial_layer_description, i.into(), |b| {
                    b.try_map_bits(f.spatial_layer_ref_id, 8, |value| match value {
                        NO_REFERENCE => Ok(SpatialDependency::Independent),
                        // §7.5 orders spatial IDs within a temporal unit. An
                        // earlier hidden frame can still have the same ID.
                        id if id <= u64::from(i) => Ok(SpatialDependency::Reference(
                            Av1SpatialId::try_new(id as u8)?,
                        )),
                        _ => Err(Av1CodecError::InvalidMetadataField {
                            field: "spatial_layer_ref_id",
                            value,
                        }),
                    })
                })?);
            }
        }
        // No recursion or unbounded expansion. At most 255 pictures with
        // seven 8-bit distances per picture, regardless of payload length.
        let temporal_group = if temporal {
            let size = b.u8_bits(f.temporal_group_size, 8)?;
            let mut entries = Vec::with_capacity(size.into());
            for i in 0..size {
                entries.push(b.scope_indexed(f.temporal_group, i.into(), |b| {
                    TemporalGroupEntry::read(b, i)
                })?);
            }
            Some(entries)
        } else {
            None
        };
        Ok(Self {
            spatial_layers_cnt_minus_1,
            spatial_layer_dimensions,
            spatial_layer_ref_id,
            temporal_group,
        })
    }
}
