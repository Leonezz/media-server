use super::super::prefix::VvcGuardBandType;
use std::sync::Arc;
use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

geometry_codes!(
    VvcCubemapPacking,
    "h274.gcmp_packing_type",
    "8.15.3.2",
    0 => OneBySix,
    1 => TwoByThree,
    2 => ThreeByTwo,
    3 => SixByOne,
    4 => HorizontalHemisphere,
    5 => VerticalHemisphere,
);
geometry_codes!(
    VvcCubemapMapping,
    "h274.gcmp_mapping_function_type",
    "8.15.3.2",
    0 => Standard,
    1 => EquiAngular,
    2 => Explicit,
);
// Equation (44), paired X, Z, Y faces in coded order.
geometry_codes!(
    VvcCubemapFaceIndex,
    "h274.gcmp_face_index",
    "8.15.1.2",
    0 => Front,
    1 => Back,
    2 => Top,
    3 => Bottom,
    4 => Right,
    5 => Left,
);
geometry_codes!(
    VvcCubemapRotation,
    "h274.gcmp_face_rotation",
    "8.15.3.2",
    0 => None,
    1 => Counterclockwise90,
    2 => HalfTurn,
    3 => Counterclockwise270,
);

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="generalized_cubemap_projection",spec=media_standards::H274_V4,syntax="8.15.3.1",semantics="8.15.3.2",
 reference(spec=media_standards::H266_V4,clause="Annex D.12.5",role=semantics))]
#[wire_transient(
    gcmp_cancel_flag,
    domain = Flag,
    doc = "Cancels any previous generalized cubemap projection."
)]
#[wire_transient(gcmp_guard_band_flag, domain = Flag, doc = "Cubemap guard band parameters follow.")]
pub struct VvcGeneralizedCubemapProjection {
    /// Persists in output order beyond this picture.
    #[wire(domain = Flag)]
    pub gcmp_persistence_flag: bool,
    /// Face layout in Table 10.
    #[wire(values = VvcCubemapPacking)]
    pub gcmp_packing_type: VvcCubemapPacking,
    /// Function for adjusting the sample location on each face.
    #[wire(values = VvcCubemapMapping)]
    pub gcmp_mapping_function_type: VvcCubemapMapping,
    /// Six full faces, or four half faces surrounding the full centre face.
    #[wire(domain = Structure)]
    pub faces: Box<[VvcCubemapFace]>,
    /// Guard bands between faces and optionally on the projected picture boundary.
    #[wire(domain = Structure)]
    pub guard_band: Option<VvcCubemapGuardBand>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "face", spec = media_standards::H274_V4,syntax = "8.15.3.1",semantics = "8.15.3.2")]
pub struct VvcCubemapFace {
    /// Cube face at this packing position.
    #[wire(values = VvcCubemapFaceIndex)]
    pub gcmp_face_index: VvcCubemapFaceIndex,
    /// Counterclockwise rotation in Table 11.
    #[wire(values = VvcCubemapRotation)]
    pub gcmp_face_rotation: VvcCubemapRotation,
    /// Coefficients for explicit mapping only.
    #[wire(domain = Structure)]
    pub mapping: Option<VvcCubemapCoefficients>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "mapping", spec = media_standards::H274_V4,syntax = "8.15.3.1",semantics = "8.15.3.2")]
pub struct VvcCubemapCoefficients {
    /// Coded horizontal coefficient, before conversion to a real number.
    #[wire(domain = Numeric)]
    pub gcmp_function_coeff_u: u8,
    /// The horizontal adjustment depends on the vertical location.
    #[wire(domain = Flag)]
    pub gcmp_function_u_affected_by_v_flag: bool,
    /// Coded vertical coefficient, before conversion to a real number.
    #[wire(domain = Numeric)]
    pub gcmp_function_coeff_v: u8,
    /// The vertical adjustment depends on the horizontal location.
    #[wire(domain = Flag)]
    pub gcmp_function_v_affected_by_u_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "guard_band", spec = media_standards::H274_V4,syntax = "8.15.3.1",semantics = "8.15.3.2")]
pub struct VvcCubemapGuardBand {
    /// Coded content type, including reserved values.
    #[wire(values = VvcGuardBandType)]
    pub gcmp_guard_band_type: VvcGuardBandType,
    /// Guard bands are also present at the exterior boundary.
    #[wire(domain = Flag)]
    pub gcmp_guard_band_boundary_exterior_flag: bool,
    /// Number of guard samples in the projected picture minus one.
    #[wire(domain = Numeric)]
    pub gcmp_guard_band_samples_minus1: u8,
}

impl VvcGeneralizedCubemapProjection {
    pub(in crate::vvc) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Arc<Self>>> {
        let f = Self::F;
        if b.bit(f.gcmp_cancel_flag)? {
            return Ok(None);
        }
        let gcmp_persistence_flag = b.bit(f.gcmp_persistence_flag)?;
        let packing = b.try_map_bits(f.gcmp_packing_type, 3, |v| {
            VvcCubemapPacking::try_from(v as u8)
        })?;
        let mapping = b.try_map_bits(f.gcmp_mapping_function_type, 2, |v| {
            VvcCubemapMapping::try_from(v as u8)
        })?;
        let count = match packing {
            VvcCubemapPacking::HorizontalHemisphere | VvcCubemapPacking::VerticalHemisphere => 5,
            _ => 6,
        };
        let mut faces = Vec::with_capacity(count);
        for i in 0..count {
            faces.push(b.scope_indexed(f.faces, i as u32, |b| {
                VvcCubemapFace::decode(b, packing, mapping, &faces)
            })?);
        }
        let guard_band = if b.bit(f.gcmp_guard_band_flag)? {
            Some(b.scope(f.guard_band, |b| -> WireCodecResult<_> {
                let g = VvcCubemapGuardBand::F;
                Ok(VvcCubemapGuardBand {
                    gcmp_guard_band_type: b.try_map_bits(g.gcmp_guard_band_type, 3, |v| {
                        VvcGuardBandType::try_from(v as u8)
                    })?,
                    gcmp_guard_band_boundary_exterior_flag: b
                        .bit(g.gcmp_guard_band_boundary_exterior_flag)?,
                    gcmp_guard_band_samples_minus1: b
                        .u8_bits(g.gcmp_guard_band_samples_minus1, 4)?,
                })
            })?)
        } else {
            None
        };
        Ok(Some(Arc::new(Self {
            gcmp_persistence_flag,
            gcmp_packing_type: packing,
            gcmp_mapping_function_type: mapping,
            faces: faces.into_boxed_slice(),
            guard_band,
        })))
    }

    pub(in crate::vvc) fn detail_bytes(&self) -> usize {
        super::arc_bytes(self, &self.faces)
    }
}

impl VvcCubemapFace {
    fn decode(
        b: &mut impl BitCursor,
        packing: VvcCubemapPacking,
        mapping: VvcCubemapMapping,
        prior: &[Self],
    ) -> WireCodecResult<Self> {
        use VvcCubemapPacking::{HorizontalHemisphere, VerticalHemisphere};
        let f = Self::F;
        let face = b.try_map_bits(f.gcmp_face_index, 3, |v| -> WireCodecResult<_> {
            let face = VvcCubemapFaceIndex::try_from(v as u8)?;
            if matches!(packing, HorizontalHemisphere | VerticalHemisphere) {
                // The centre index is the first field establishing constraints
                // on the two preceding faces, including their rotations.
                if prior.len() == 2 {
                    for side in prior {
                        check_axis(face, side.gcmp_face_index)?;
                        check_rotation(
                            packing,
                            face,
                            side.gcmp_face_index,
                            side.gcmp_face_rotation,
                        )?;
                    }
                } else if let Some(centre) = prior.get(2) {
                    check_axis(centre.gcmp_face_index, face)?;
                }
            }
            Ok(face)
        })?;
        let rotation = b.try_map_bits(f.gcmp_face_rotation, 2, |v| -> WireCodecResult<_> {
            let rotation = VvcCubemapRotation::try_from(v as u8)?;
            if matches!(packing, HorizontalHemisphere | VerticalHemisphere)
                && let Some(centre) = prior.get(2)
            {
                check_rotation(packing, centre.gcmp_face_index, face, rotation)?;
            }
            Ok(rotation)
        })?;
        let mapping = if mapping == VvcCubemapMapping::Explicit {
            Some(b.scope(f.mapping, |b| -> WireCodecResult<_> {
                let g = VvcCubemapCoefficients::F;
                Ok(VvcCubemapCoefficients {
                    gcmp_function_coeff_u: b.u8_bits(g.gcmp_function_coeff_u, 7)?,
                    gcmp_function_u_affected_by_v_flag: b
                        .bit(g.gcmp_function_u_affected_by_v_flag)?,
                    gcmp_function_coeff_v: b.u8_bits(g.gcmp_function_coeff_v, 7)?,
                    gcmp_function_v_affected_by_u_flag: b
                        .bit(g.gcmp_function_v_affected_by_u_flag)?,
                })
            })?)
        } else {
            None
        };
        Ok(Self {
            gcmp_face_index: face,
            gcmp_face_rotation: rotation,
            mapping,
        })
    }
}

fn check_axis(centre: VvcCubemapFaceIndex, side: VvcCubemapFaceIndex) -> WireCodecResult<()> {
    if u8::from(centre) / 2 == u8::from(side) / 2 {
        return Err(WireCodecError::InvalidData(
            "hemisphere side on centre face axis",
        ));
    }
    Ok(())
}

fn check_rotation(
    packing: VvcCubemapPacking,
    centre: VvcCubemapFaceIndex,
    side: VvcCubemapFaceIndex,
    rotation: VvcCubemapRotation,
) -> WireCodecResult<()> {
    use VvcCubemapFaceIndex::*;
    // §8.15.3.2 swaps the two allowed pairs of quarter turns for type 5.
    let horizontal_even = match centre {
        Front | Back => true,
        Top | Bottom => side == Back,
        Left | Right => side == Front,
    };
    let even = matches!(
        rotation,
        VvcCubemapRotation::None | VvcCubemapRotation::HalfTurn
    );
    if even != (horizontal_even == (packing == VvcCubemapPacking::HorizontalHemisphere)) {
        return Err(WireCodecError::InvalidData(
            "invalid hemisphere face rotation",
        ));
    }
    Ok(())
}
