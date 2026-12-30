use super::{
    BitCursor, VvcFaceValues, WireCodecResult, WireSchema, bounded, count, finish, magnitude,
    precision, sign, storage,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="keypoint_layout",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
#[wire_transient(
    gfv_coordinate_z_present_flag,
    domain = Flag,
    doc = "Z coordinates and their maximum extent are present."
)]
pub struct VvcFaceKeypointLayout {
    /// Fixed-point precision minus one.
    #[wire(domain = Numeric)]
    pub gfv_coordinate_precision_factor_minus1: u8,
    /// Number of keypoints minus one, also used for matrix count derivation.
    #[wire(domain = Numeric)]
    pub gfv_num_kps_minus1: u16,
    /// Z maximum minus one. Absent for 2D data.
    #[wire(domain = Numeric)]
    pub gfv_coordinate_z_max_value_minus1: Option<u16>,
}

impl VvcFaceKeypointLayout {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            gfv_coordinate_precision_factor_minus1: precision(
                b,
                f.gfv_coordinate_precision_factor_minus1,
            )?,
            gfv_num_kps_minus1: count(b, f.gfv_num_kps_minus1)?,
            gfv_coordinate_z_max_value_minus1: if b.bit(f.gfv_coordinate_z_present_flag)? {
                Some(bounded(b, f.gfv_coordinate_z_max_value_minus1, u16::MAX.into())? as u16)
            } else {
                None
            },
        })
    }
    pub(super) fn z(self) -> bool {
        self.gfv_coordinate_z_max_value_minus1.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcFacePointData {
    Absolute(VvcFaceValues<VvcFaceKeypoint>),
    Delta(VvcFaceValues<VvcFaceKeypointDelta>),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="keypoints",spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
pub struct VvcFaceKeypoints {
    /// Deltas instead of absolute coordinates.
    #[wire(domain = Flag)]
    pub gfv_kps_pred_flag: bool,
    /// Signalled on a base or absolute instance, inherited otherwise.
    #[wire(domain = Structure)]
    pub layout: Option<VvcFaceKeypointLayout>,
    /// Values follow in point order when the point count is known.
    #[wire(domain = Structure, rename = "point")]
    pub points: Option<VvcFacePointData>,
}

macro_rules! points {
    ($name:ident,$label:literal,$x:ident,$xs:ident,$y:ident,$ys:ident,$z:ident,$zs:ident) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
        #[wire(name=$label,spec=media_standards::H274_V4,syntax="8.36.1.1",semantics="8.36.1.2")]
        pub struct $name {
            /// Absolute horizontal magnitude, before applying the precision factor.
            #[wire(domain = Numeric)]
            pub $x: u64,
            /// Present for nonzero horizontal values.
            #[wire(domain = Flag)]
            pub $xs: Option<bool>,
            /// Absolute vertical magnitude, before applying the precision factor.
            #[wire(domain = Numeric)]
            pub $y: u64,
            /// Present for nonzero vertical values.
            #[wire(domain = Flag)]
            pub $ys: Option<bool>,
            /// Absolute depth magnitude in 3D data only.
            #[wire(domain = Numeric)]
            pub $z: Option<u64>,
            /// Present for nonzero depth values.
            #[wire(domain = Flag)]
            pub $zs: Option<bool>,
        }

        impl $name {
            fn read(
                b: &mut impl BitCursor,
                layout: VvcFaceKeypointLayout,
                maximum: u64,
                budget: usize,
            ) -> WireCodecResult<VvcFaceValues<Self>> {
                let f = Self::F;
                let n = u32::from(layout.gfv_num_kps_minus1) + 1;
                let mut points = storage(b, n.into(), 2 + u32::from(layout.z()), budget);
                for i in 0..n {
                    let point = b.scope_indexed(VvcFaceKeypoints::F.points, i, |b| {
                        let x = magnitude(b, f.$x, maximum)?;
                        let xs = sign(b, f.$xs, x != 0)?;
                        let y = magnitude(b, f.$y, maximum)?;
                        let ys = sign(b, f.$ys, y != 0)?;
                        let z = layout
                            .z()
                            .then(|| magnitude(b, f.$z, maximum))
                            .transpose()?;
                        let zs = sign(b, f.$zs, z.is_some_and(|v| v != 0))?;
                        Ok::<_, wire_codec::WireCodecError>(Self {
                            $x: x,
                            $xs: xs,
                            $y: y,
                            $ys: ys,
                            $z: z,
                            $zs: zs,
                        })
                    })?;
                    if let Some(values) = &mut points {
                        values.push(point);
                    }
                }
                finish(points, n.into())
            }
        }
    };
}

points!(
    VvcFaceKeypoint,
    "keypoint",
    gfv_coordinate_x_abs,
    gfv_coordinate_x_sign_flag,
    gfv_coordinate_y_abs,
    gfv_coordinate_y_sign_flag,
    gfv_coordinate_z_abs,
    gfv_coordinate_z_sign_flag
);
points!(
    VvcFaceKeypointDelta,
    "keypoint_delta",
    gfv_coordinate_dx_abs,
    gfv_coordinate_dx_sign_flag,
    gfv_coordinate_dy_abs,
    gfv_coordinate_dy_sign_flag,
    gfv_coordinate_dz_abs,
    gfv_coordinate_dz_sign_flag
);

impl VvcFaceKeypoints {
    pub(super) fn heap_bytes(&self) -> usize {
        match &self.points {
            Some(VvcFacePointData::Absolute(p)) => p.heap_bytes(),
            Some(VvcFacePointData::Delta(p)) => p.heap_bytes(),
            None => 0,
        }
    }

    pub(super) fn decode(
        b: &mut impl BitCursor,
        base: bool,
        inherited: Option<VvcFaceKeypointLayout>,
        budget: usize,
    ) -> WireCodecResult<Self> {
        let pred = b.bit(Self::F.gfv_kps_pred_flag)?;
        let layout = if base || !pred {
            Some(b.scope(Self::F.layout, VvcFaceKeypointLayout::decode)?)
        } else {
            inherited
        };
        let points = if let Some(layout) = layout {
            // Both endpoints are inclusive. Absolute values can be 2^32 and
            // differences can be 2^33, neither fits a u32.
            let max = 1u64 << (layout.gfv_coordinate_precision_factor_minus1 + 1 + u8::from(pred));
            Some(if pred {
                VvcFacePointData::Delta(VvcFaceKeypointDelta::read(b, layout, max, budget)?)
            } else {
                VvcFacePointData::Absolute(VvcFaceKeypoint::read(b, layout, max, budget)?)
            })
        } else {
            None
        };
        Ok(Self {
            gfv_kps_pred_flag: pred,
            layout,
            points,
        })
    }
}
