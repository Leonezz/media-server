//! H.274 §8.20. Camera order is the SDI ViewId list, independently
//! of which layers remain after OLS extraction.
use super::multiview::view_count_minus1;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.camera_exponent", spec = media_standards::H274_V4, clause = "8.20.2")]
pub enum VvcCameraExponent {
    #[inspect(range = 0..=62)]
    Specified(u8),
    /// The corresponding camera quantity is unspecified. The other
    /// quantities and remaining cameras are still present.
    #[inspect(value = 63, status = reserved)]
    Unspecified,
}

fn precision(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u8> {
    b.try_map_ue(field, |p| {
        (p <= 31)
            .then_some(p as u8)
            .ok_or(WireCodecError::InvalidData(
                "invalid camera parameter precision",
            ))
    })
}

// Table 16. Code 0 has a separate width rule. As in VTM's
// xGetSyntaxElementLen, consume the nonzero width for reserved code 63
// to keep later fields aligned, without interpreting the quantity.
fn component(
    b: &mut impl BitCursor,
    prec: u8,
    sign: FieldSpec,
    exponent: FieldSpec,
    mantissa: FieldSpec,
) -> WireCodecResult<(bool, VvcCameraExponent, u64)> {
    let negative = b.bit(sign)?;
    let code = b.u8_bits(exponent, 6)?;
    let e = match code {
        63 => VvcCameraExponent::Unspecified,
        _ => VvcCameraExponent::Specified(code),
    };
    let width = match code {
        0 => prec.saturating_sub(30),
        _ => (code + prec).saturating_sub(31),
    };
    let n = if width == 0 {
        0
    } else {
        b.bits(mantissa, width.into())?
    };
    Ok((negative, e, n))
}

/// Intrinsic camera parameters in Table 16 order. A zero-width mantissa
/// has value zero and consumes no bits. All encoded mantissas are lossless.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "intrinsic_view", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcIntrinsicView {
    /// True for a negative horizontal focal length.
    #[wire(domain = Flag)]
    pub sign_focal_length_x: bool,
    /// Exponent code of the horizontal focal length.
    #[wire(values = VvcCameraExponent)]
    pub exponent_focal_length_x: VvcCameraExponent,
    /// Variable-width mantissa of the horizontal focal length.
    #[wire(domain = Numeric)]
    pub mantissa_focal_length_x: u64,
    /// True for a negative vertical focal length.
    #[wire(domain = Flag)]
    pub sign_focal_length_y: bool,
    /// Exponent code of the vertical focal length.
    #[wire(values = VvcCameraExponent)]
    pub exponent_focal_length_y: VvcCameraExponent,
    /// Variable-width mantissa of the vertical focal length.
    #[wire(domain = Numeric)]
    pub mantissa_focal_length_y: u64,
    /// True for a negative horizontal principal point coordinate.
    #[wire(domain = Flag)]
    pub sign_principal_point_x: bool,
    /// Exponent code of the horizontal principal point coordinate.
    #[wire(values = VvcCameraExponent)]
    pub exponent_principal_point_x: VvcCameraExponent,
    /// Variable-width mantissa of the horizontal principal point coordinate.
    #[wire(domain = Numeric)]
    pub mantissa_principal_point_x: u64,
    /// True for a negative vertical principal point coordinate.
    #[wire(domain = Flag)]
    pub sign_principal_point_y: bool,
    /// Exponent code of the vertical principal point coordinate.
    #[wire(values = VvcCameraExponent)]
    pub exponent_principal_point_y: VvcCameraExponent,
    /// Variable-width mantissa of the vertical principal point coordinate.
    #[wire(domain = Numeric)]
    pub mantissa_principal_point_y: u64,
    /// True for a negative skew factor.
    #[wire(domain = Flag)]
    pub sign_skew_factor: bool,
    /// Exponent code of the skew factor.
    #[wire(values = VvcCameraExponent)]
    pub exponent_skew_factor: VvcCameraExponent,
    /// Variable-width mantissa of the skew factor.
    #[wire(domain = Numeric)]
    pub mantissa_skew_factor: u64,
}

impl VvcIntrinsicView {
    fn decode(b: &mut impl BitCursor, focal: u8, point: u8, skew: u8) -> WireCodecResult<Self> {
        let f = Self::F;
        let (sign_focal_length_x, exponent_focal_length_x, mantissa_focal_length_x) = component(
            b,
            focal,
            f.sign_focal_length_x,
            f.exponent_focal_length_x,
            f.mantissa_focal_length_x,
        )?;
        let (sign_focal_length_y, exponent_focal_length_y, mantissa_focal_length_y) = component(
            b,
            focal,
            f.sign_focal_length_y,
            f.exponent_focal_length_y,
            f.mantissa_focal_length_y,
        )?;
        let (sign_principal_point_x, exponent_principal_point_x, mantissa_principal_point_x) =
            component(
                b,
                point,
                f.sign_principal_point_x,
                f.exponent_principal_point_x,
                f.mantissa_principal_point_x,
            )?;
        let (sign_principal_point_y, exponent_principal_point_y, mantissa_principal_point_y) =
            component(
                b,
                point,
                f.sign_principal_point_y,
                f.exponent_principal_point_y,
                f.mantissa_principal_point_y,
            )?;
        let (sign_skew_factor, exponent_skew_factor, mantissa_skew_factor) = component(
            b,
            skew,
            f.sign_skew_factor,
            f.exponent_skew_factor,
            f.mantissa_skew_factor,
        )?;
        Ok(Self {
            sign_focal_length_x,
            exponent_focal_length_x,
            mantissa_focal_length_x,
            sign_focal_length_y,
            exponent_focal_length_y,
            mantissa_focal_length_y,
            sign_principal_point_x,
            exponent_principal_point_x,
            mantissa_principal_point_x,
            sign_principal_point_y,
            exponent_principal_point_y,
            mantissa_principal_point_y,
            sign_skew_factor,
            exponent_skew_factor,
            mantissa_skew_factor,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "intrinsic_parameters", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcIntrinsicParameters {
    /// One set can apply to every camera, including a single camera.
    #[wire(domain = Flag)]
    pub intrinsic_params_equal_flag: bool,
    /// Negative binary exponent of the maximum focal length truncation error.
    #[wire(domain = Numeric)]
    pub prec_focal_length: u8,
    /// Negative binary exponent of the maximum principal point truncation error.
    #[wire(domain = Numeric)]
    pub prec_principal_point: u8,
    /// Negative binary exponent of the maximum skew truncation error.
    #[wire(domain = Numeric)]
    pub prec_skew_factor: u8,
    /// Exactly the sets present in syntax order, without expanding shared data.
    #[wire(domain = Structure, rename = "view")]
    pub views: Box<[VvcIntrinsicView]>,
}

impl VvcIntrinsicParameters {
    fn decode(b: &mut impl BitCursor, total: u8) -> WireCodecResult<Self> {
        let f = Self::F;
        let shared = b.bit(f.intrinsic_params_equal_flag)?;
        let focal = precision(b, f.prec_focal_length)?;
        let point = precision(b, f.prec_principal_point)?;
        let skew = precision(b, f.prec_skew_factor)?;
        let count = if shared { 1 } else { total };
        let mut views = Vec::with_capacity(count.into());
        for i in 0..count {
            views.push(b.scope_indexed(f.views, i.into(), |b| {
                VvcIntrinsicView::decode(b, focal, point, skew)
            })?);
        }
        Ok(Self {
            intrinsic_params_equal_flag: shared,
            prec_focal_length: focal,
            prec_principal_point: point,
            prec_skew_factor: skew,
            views: views.into_boxed_slice(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "rotation_element", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcRotationElement {
    /// True for a negative rotation matrix entry.
    #[wire(domain = Flag)]
    pub sign_r: bool,
    /// Exponent code of the rotation matrix entry.
    #[wire(values = VvcCameraExponent)]
    pub exponent_r: VvcCameraExponent,
    /// Variable-width mantissa of the rotation matrix entry.
    #[wire(domain = Numeric)]
    pub mantissa_r: u64,
}

/// The translation component follows all three rotation components of this row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "extrinsic_row", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcExtrinsicRow {
    /// Three columns of the rotation matrix in Table 16 order.
    #[wire(domain = Structure, rename = "column")]
    pub columns: [VvcRotationElement; 3],
    /// True for a negative translation vector component.
    #[wire(domain = Flag)]
    pub sign_t: bool,
    /// Exponent code of the translation vector component.
    #[wire(values = VvcCameraExponent)]
    pub exponent_t: VvcCameraExponent,
    /// Variable-width mantissa of the translation vector component.
    #[wire(domain = Numeric)]
    pub mantissa_t: u64,
}

impl VvcExtrinsicRow {
    fn decode(b: &mut impl BitCursor, rotation: u8, translation: u8) -> WireCodecResult<Self> {
        let f = Self::F;
        let mut column = |k| -> WireCodecResult<VvcRotationElement> {
            b.scope_indexed(f.columns, k, |b| {
                let r = VvcRotationElement::F;
                let (sign_r, exponent_r, mantissa_r) =
                    component(b, rotation, r.sign_r, r.exponent_r, r.mantissa_r)?;
                Ok(VvcRotationElement {
                    sign_r,
                    exponent_r,
                    mantissa_r,
                })
            })
        };
        let columns = [column(0)?, column(1)?, column(2)?];
        let (sign_t, exponent_t, mantissa_t) =
            component(b, translation, f.sign_t, f.exponent_t, f.mantissa_t)?;
        Ok(Self {
            columns,
            sign_t,
            exponent_t,
            mantissa_t,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "extrinsic_view", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcExtrinsicView {
    /// Rotation matrix and translation vector in row order.
    #[wire(domain = Structure, rename = "row")]
    pub rows: [VvcExtrinsicRow; 3],
}

impl VvcExtrinsicView {
    /// §8.20.2, Eq. (54). One reserved exponent affects the whole matrix.
    pub fn rotation_specified(&self) -> bool {
        self.rows
            .iter()
            .flat_map(|r| r.columns.iter())
            .all(|c| c.exponent_r != VvcCameraExponent::Unspecified)
    }

    /// §8.20.2, Eq. (55). The translation vector is independent of rotation.
    pub fn translation_specified(&self) -> bool {
        self.rows
            .iter()
            .all(|r| r.exponent_t != VvcCameraExponent::Unspecified)
    }

    fn decode(b: &mut impl BitCursor, rotation: u8, translation: u8) -> WireCodecResult<Self> {
        let mut row = |j| {
            b.scope_indexed(Self::F.rows, j, |b| {
                VvcExtrinsicRow::decode(b, rotation, translation)
            })
        };
        Ok(Self {
            rows: [row(0)?, row(1)?, row(2)?],
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "extrinsic_parameters", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
pub struct VvcExtrinsicParameters {
    /// Negative binary exponent of the maximum rotation truncation error.
    #[wire(domain = Numeric)]
    pub prec_rotation_param: u8,
    /// Negative binary exponent of the maximum translation truncation error.
    #[wire(domain = Numeric)]
    pub prec_translation_param: u8,
    /// One extrinsic parameter set per camera in SDI view order.
    #[wire(domain = Structure, rename = "view")]
    pub views: Box<[VvcExtrinsicView]>,
}

impl VvcExtrinsicParameters {
    fn decode(b: &mut impl BitCursor, total: u8) -> WireCodecResult<Self> {
        let f = Self::F;
        let rotation = precision(b, f.prec_rotation_param)?;
        let translation = precision(b, f.prec_translation_param)?;
        let mut views = Vec::with_capacity(total.into());
        for i in 0..total {
            views.push(b.scope_indexed(f.views, i.into(), |b| {
                VvcExtrinsicView::decode(b, rotation, translation)
            })?);
        }
        Ok(Self {
            prec_rotation_param: rotation,
            prec_translation_param: translation,
            views: views.into_boxed_slice(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "multiview_acquisition_info", spec = media_standards::H274_V4, syntax = "8.20.1", semantics = "8.20.2")]
#[wire_transient(intrinsic_param_flag, domain = Flag, doc = "Intrinsic camera parameters follow.")]
#[wire_transient(extrinsic_param_flag, domain = Flag, doc = "Extrinsic camera parameters follow.")]
pub struct VvcMultiviewAcquisitionInfo {
    /// Always present, including when both sets are absent or shared.
    #[wire(domain = Numeric)]
    pub num_views_minus1: u8,
    /// Optional intrinsics, shared by all views or signalled separately.
    #[wire(domain = Structure)]
    pub intrinsic: Option<VvcIntrinsicParameters>,
    /// Optional rotation matrices and translation vectors.
    #[wire(domain = Structure)]
    pub extrinsic: Option<VvcExtrinsicParameters>,
}

impl VvcMultiviewAcquisitionInfo {
    /// Look up a camera by its index into the SDI ViewId list.
    pub fn intrinsic_view(&self, index: usize) -> Option<&VvcIntrinsicView> {
        let params = self.intrinsic.as_ref()?;
        if index > usize::from(self.num_views_minus1) {
            return None;
        }
        params.views.get(if params.intrinsic_params_equal_flag {
            0
        } else {
            index
        })
    }

    pub(super) fn detail_bytes(&self) -> usize {
        self.intrinsic
            .as_ref()
            .map_or(0, |p| size_of_val(&*p.views))
            + self
                .extrinsic
                .as_ref()
                .map_or(0, |p| size_of_val(&*p.views))
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let intrinsic = b.bit(f.intrinsic_param_flag)?;
        let extrinsic = b.bit(f.extrinsic_param_flag)?;
        let last = view_count_minus1(b, f.num_views_minus1)?;
        let intrinsic = intrinsic
            .then(|| b.scope(f.intrinsic, |b| VvcIntrinsicParameters::decode(b, last + 1)))
            .transpose()?;
        let extrinsic = extrinsic
            .then(|| b.scope(f.extrinsic, |b| VvcExtrinsicParameters::decode(b, last + 1)))
            .transpose()?;
        Ok(Self {
            num_views_minus1: last,
            intrinsic,
            extrinsic,
        })
    }
}
