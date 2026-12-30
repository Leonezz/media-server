use super::{
    Arc, BitCursor, InspectLabel, VvcFaceKeypointLayout, WireCodecError, WireCodecResult,
    WireSchema, arc_size, bounded, count, precision,
};
mod values;
pub use values::{
    VvcEnhancementMatrixDelta, VvcEnhancementMatrixElement, VvcFaceMatrixDelta,
    VvcFaceMatrixElement, VvcMatrixData,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.gfv_matrix_type_idx",spec=media_standards::H274_V4,clause="8.36.1.2")]
pub enum VvcFaceMatrixType {
    #[inspect(value = 0)]
    Affine,
    #[inspect(value = 1)]
    Covariance,
    #[inspect(value = 2)]
    Mouth,
    #[inspect(value = 3)]
    Eye,
    #[inspect(value = 4)]
    HeadRotation,
    #[inspect(value = 5)]
    HeadTranslation,
    #[inspect(value = 6)]
    HeadLocation,
    #[inspect(value = 7)]
    CompactFeature,
    #[inspect(range=8..=31)]
    ApplicationDefined(u8),
    #[inspect(range=32..=63,status=reserved)]
    Reserved(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gfv_matrix_descriptor",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
pub struct VvcFaceMatrixDescriptor {
    /// Table 33. Ignore just this group for a reserved value.
    #[wire(values=VvcFaceMatrixType)]
    pub gfv_matrix_type_idx: VvcFaceMatrixType,
    /// Whether the group has one matrix per keypoint.
    #[wire(domain = Flag)]
    pub gfv_num_matrices_equal_to_num_kps_flag: Option<bool>,
    /// Conditional count code, skipping the keypoint count.
    #[wire(domain = Numeric)]
    pub gfv_num_matrices_info: Option<u16>,
    /// Explicit number of matrices minus one.
    #[wire(domain = Numeric)]
    pub gfv_num_matrices_minus1: Option<u16>,
    /// Explicit width minus one.
    #[wire(domain = Numeric)]
    pub gfv_matrix_width_minus1: Option<u16>,
    /// Explicit height minus one.
    #[wire(domain = Numeric)]
    pub gfv_matrix_height_minus1: Option<u16>,
    /// Explicit dimension for a head transformation without coordinates.
    #[wire(domain = Flag, rename = "gfv_matrix_for_3D_space_flag")]
    pub gfv_matrix_for_3d_space_flag: Option<bool>,
    // Equations (121) and (122) fix these values on the base, including
    // dependencies on its keypoint count and dimensionality.
    #[wire(skip)]
    dimensions: (u16, u16, u16),
}

impl VvcFaceMatrixDescriptor {
    /// Number of matrices, width and height, including inferred values.
    pub fn dimensions(self) -> (u16, u16, u16) {
        self.dimensions
    }

    fn decode(
        b: &mut impl BitCursor,
        points: Option<VvcFaceKeypointLayout>,
    ) -> WireCodecResult<Self> {
        use VvcFaceMatrixType::*;
        let f = Self::F;
        let kind = b.try_map_bits(f.gfv_matrix_type_idx, 6, |v| {
            Ok(match v as u8 {
                0 | 1 if points.is_none() => {
                    return Err(WireCodecError::InvalidData(
                        "GFV matrix type requires keypoints",
                    ));
                }
                0 => Affine,
                1 => Covariance,
                2 => Mouth,
                3 => Eye,
                4 => HeadRotation,
                5 => HeadTranslation,
                6 => HeadLocation,
                7 => CompactFeature,
                v @ 8..=31 => ApplicationDefined(v),
                v => Reserved(v),
            })
        })?;
        let mut descriptor = Self {
            gfv_matrix_type_idx: kind,
            gfv_num_matrices_equal_to_num_kps_flag: None,
            gfv_num_matrices_info: None,
            gfv_num_matrices_minus1: None,
            gfv_matrix_width_minus1: None,
            gfv_matrix_height_minus1: None,
            gfv_matrix_for_3d_space_flag: None,
            dimensions: (0, 0, 0),
        };
        descriptor.dimensions = match kind {
            Affine | Covariance => {
                let layout = points.expect("required for this type");
                let n = layout.gfv_num_kps_minus1;
                let equal = b.bit(f.gfv_num_matrices_equal_to_num_kps_flag)?;
                descriptor.gfv_num_matrices_equal_to_num_kps_flag = Some(equal);
                let matrices = if equal {
                    n + 1
                } else {
                    let info = count(b, f.gfv_num_matrices_info)?;
                    descriptor.gfv_num_matrices_info = Some(info);
                    info + 1 + u16::from(info >= n)
                };
                let side = 2 + u16::from(layout.z());
                (matrices, side, side)
            }
            HeadRotation | HeadTranslation | HeadLocation => {
                let z = if let Some(layout) = points {
                    layout.z()
                } else {
                    let z = b.bit(f.gfv_matrix_for_3d_space_flag)?;
                    descriptor.gfv_matrix_for_3d_space_flag = Some(z);
                    z
                };
                let height = 2 + u16::from(z);
                (1, if kind == HeadRotation { height } else { 1 }, height)
            }
            Mouth | Eye | CompactFeature | ApplicationDefined(_) | Reserved(_) => {
                let matrices = if matches!(kind, Mouth | Eye) {
                    1
                } else {
                    let n = count(b, f.gfv_num_matrices_minus1)?;
                    descriptor.gfv_num_matrices_minus1 = Some(n);
                    n + 1
                };
                let width = count(b, f.gfv_matrix_width_minus1)?;
                let height = count(b, f.gfv_matrix_height_minus1)?;
                descriptor.gfv_matrix_width_minus1 = Some(width);
                descriptor.gfv_matrix_height_minus1 = Some(height);
                (matrices, width + 1, height + 1)
            }
        };
        Ok(descriptor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gfv_matrix_layout",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
#[wire_transient(gfv_num_matrix_types_minus1, domain = Numeric, doc = "Number of descriptors minus one.")]
pub struct VvcFaceMatrixLayout {
    /// Number of fractional bits minus one.
    #[wire(domain = Numeric)]
    pub gfv_matrix_element_precision_factor_minus1: u8,
    /// One descriptor for each type, in coding order.
    #[wire(domain = Structure, rename = "descriptor")]
    pub types: Box<[VvcFaceMatrixDescriptor]>,
}

impl VvcFaceMatrixLayout {
    fn decode(
        b: &mut impl BitCursor,
        points: Option<VvcFaceKeypointLayout>,
    ) -> WireCodecResult<Arc<Self>> {
        let f = Self::F;
        let bits = precision(b, f.gfv_matrix_element_precision_factor_minus1)?;
        let n = bounded(b, f.gfv_num_matrix_types_minus1, 63)? + 1;
        let mut types = Vec::new();
        for i in 0..n {
            types
                .push(b.scope_indexed(f.types, i, |b| VvcFaceMatrixDescriptor::decode(b, points))?);
        }
        Ok(Arc::new(Self {
            gfv_matrix_element_precision_factor_minus1: bits,
            types: types.into_boxed_slice(),
        }))
    }

    pub fn retained_heap_bytes(&self) -> usize {
        arc_size::<Self>() + size_of_val(self.types.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gfv_matrices",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
#[wire_scope(matrix, doc = "Matrix within a group.")]
#[wire_scope(row, doc = "Matrix row.")]
#[wire_scope(element, doc = "Matrix element in column order.")]
pub struct VvcFaceMatrices {
    /// Absent for a base message, where it is inferred to be false.
    #[wire(domain = Flag)]
    pub gfv_matrix_pred_flag: Option<bool>,
    /// Inherited from the base for prediction. None if unavailable.
    #[wire(domain = Structure)]
    pub layout: Option<Arc<VvcFaceMatrixLayout>>,
    /// One or more matrices per descriptor.
    #[wire(domain = Structure, rename = "group")]
    pub values: Option<VvcMatrixData>,
}

impl VvcFaceMatrices {
    pub(super) fn decode(
        b: &mut impl BitCursor,
        base: bool,
        points: Option<VvcFaceKeypointLayout>,
        inherited: Option<&Arc<VvcFaceMatrixLayout>>,
        budget: usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let flag = (!base)
            .then(|| {
                b.try_map_bit(f.gfv_matrix_pred_flag, |pred| {
                    // §8.36.1.2 requires a coordinate group even if affine or
                    // covariance descriptors were inherited rather than coded here.
                    if pred
                        && points.is_none()
                        && inherited.is_some_and(|layout| {
                            layout.types.iter().any(|d| {
                                matches!(
                                    d.gfv_matrix_type_idx,
                                    VvcFaceMatrixType::Affine | VvcFaceMatrixType::Covariance
                                )
                            })
                        })
                    {
                        return Err(WireCodecError::InvalidData(
                            "predicted GFV matrix type requires keypoints",
                        ));
                    }
                    Ok(pred)
                })
            })
            .transpose()?;
        let pred = flag.unwrap_or(false);
        let layout = if pred {
            inherited.cloned()
        } else {
            Some(b.scope(f.layout, |b| VvcFaceMatrixLayout::decode(b, points))?)
        };
        let values = layout
            .as_ref()
            .map(|layout| {
                VvcMatrixData::face(
                    b,
                    layout,
                    pred,
                    budget.saturating_sub(layout.retained_heap_bytes()),
                )
            })
            .transpose()?;
        Ok(Self {
            gfv_matrix_pred_flag: flag,
            layout,
            values,
        })
    }
    pub(super) fn heap_bytes(&self) -> usize {
        self.layout.as_ref().map_or(0, |l| l.retained_heap_bytes())
            + self.values.as_ref().map_or(0, VvcMatrixData::heap_bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gefv_matrix_size",spec=media_standards::H274_V4,syntax="8.36.2.1",semantics="8.36.2.2")]
pub struct VvcEnhancementMatrixSize {
    /// Height minus one, signalled before width.
    #[wire(domain = Numeric)]
    pub gefv_matrix_height_minus1: u16,
    /// Width minus one.
    #[wire(domain = Numeric)]
    pub gefv_matrix_width_minus1: u16,
}

impl VvcEnhancementMatrixSize {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        Ok(Self {
            gefv_matrix_height_minus1: count(b, Self::F.gefv_matrix_height_minus1)?,
            gefv_matrix_width_minus1: count(b, Self::F.gefv_matrix_width_minus1)?,
        })
    }
    pub(super) fn dimensions(self) -> (u16, u16) {
        (
            self.gefv_matrix_width_minus1 + 1,
            self.gefv_matrix_height_minus1 + 1,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gefv_matrix_layout",spec=media_standards::H274_V4,syntax="8.36.2.1",semantics="8.36.2.2")]
#[wire_transient(gefv_num_matrices_minus1, domain = Numeric, doc = "Number of matrix sizes minus one.")]
pub struct VvcEnhancementMatrixLayout {
    /// Number of fractional bits minus one.
    #[wire(domain = Numeric)]
    pub gefv_matrix_element_precision_factor_minus1: u8,
    /// One size per enhancement matrix.
    #[wire(domain = Structure, rename = "size")]
    pub sizes: Box<[VvcEnhancementMatrixSize]>,
}

impl VvcEnhancementMatrixLayout {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Arc<Self>> {
        let f = Self::F;
        let bits = precision(b, f.gefv_matrix_element_precision_factor_minus1)?;
        let n = count(b, f.gefv_num_matrices_minus1)?;
        let mut sizes = Vec::new();
        for i in 0..=n {
            sizes.push(b.scope_indexed(f.sizes, i.into(), VvcEnhancementMatrixSize::decode)?);
        }
        Ok(Arc::new(Self {
            gefv_matrix_element_precision_factor_minus1: bits,
            sizes: sizes.into_boxed_slice(),
        }))
    }

    pub fn retained_heap_bytes(&self) -> usize {
        arc_size::<Self>() + size_of_val(self.sizes.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="gefv_matrices",spec=media_standards::H274_V4,syntax="8.36.2.1",semantics="8.36.2.2")]
#[wire_scope(row, doc = "Matrix row.")]
#[wire_scope(element, doc = "Matrix element in column order.")]
pub struct VvcEnhancementMatrices {
    /// Absent for a base message, where it is inferred to be false.
    #[wire(domain = Flag)]
    pub gefv_matrix_pred_flag: Option<bool>,
    /// Inherited from the base for prediction. None if unavailable.
    #[wire(domain = Structure)]
    pub layout: Option<Arc<VvcEnhancementMatrixLayout>>,
    /// Enhancement matrices in coding order.
    #[wire(domain = Structure, rename = "matrix")]
    pub values: Option<VvcMatrixData>,
}
impl VvcEnhancementMatrices {
    pub(super) fn decode(
        b: &mut impl BitCursor,
        base: bool,
        inherited: Option<&Arc<VvcEnhancementMatrixLayout>>,
        budget: usize,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let flag = (!base)
            .then(|| b.bit(f.gefv_matrix_pred_flag))
            .transpose()?;
        let pred = flag.unwrap_or(false);
        let layout = if pred {
            inherited.cloned()
        } else {
            Some(b.scope(f.layout, VvcEnhancementMatrixLayout::decode)?)
        };
        let values = layout
            .as_ref()
            .map(|layout| {
                VvcMatrixData::enhancement(
                    b,
                    layout,
                    pred,
                    budget.saturating_sub(layout.retained_heap_bytes()),
                )
            })
            .transpose()?;
        Ok(Self {
            gefv_matrix_pred_flag: flag,
            layout,
            values,
        })
    }
    pub(super) fn heap_bytes(&self) -> usize {
        self.layout.as_ref().map_or(0, |l| l.retained_heap_bytes())
            + self.values.as_ref().map_or(0, VvcMatrixData::heap_bytes)
    }
}
