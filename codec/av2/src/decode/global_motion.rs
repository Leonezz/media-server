//! Independently reconstruct the six AV2 global motion parameters (§5.18.9)
//! for the projected temporal reference list. Keep only verified models and
//! relative distances, never a backend picture or a second pixel buffer.

use super::DecodeError;
use crate::{
    assembly::Av2CodedFrame,
    frame::{Av2GlobalModel, NUM_REF_FRAMES, REFS_PER_FRAME, relative_distance},
};

const WARPEDMODEL_PREC_BITS: u32 = 16;
const GM_ALPHA_PREC_BITS: u32 = 10;
const GM_TRANS_PREC_BITS: u32 = 3;
const IDENTITY: [i32; 6] = [
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
];

// rav2d 0.4.4 exposes the model and its repr(i8) discriminant through
// FrameHeader, but does not export the WarpedMotionType name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
enum Kind {
    Identity = 0,
    RotZoom = 2,
    Affine = 3,
}

#[derive(Clone, Copy, Debug)]
struct Warp {
    kind: Kind,
    matrix: [i32; 6],
    distance: i32,
}

const DEFAULT_WARP: Warp = Warp {
    kind: Kind::Identity,
    matrix: IDENTITY,
    distance: 1,
};

fn round_signed(value: i64, shift: u32) -> i64 {
    (value + (1 << (shift - 1)) - i64::from(value < 0)) >> shift
}

/// §7.13.3.22, specialized to |get_relative_dist| in 1..=127. The 129
/// Div_Lut entries are the nearest integers to 2^(9+7) / (2^7 + f).
fn resolve_divisor(distance: u32) -> (u32, i64) {
    const DIV_LUT_BITS: u32 = 7;
    const DIV_LUT_PREC_BITS: u32 = 9;
    let n = distance.ilog2();
    let f = (distance - (1 << n)) << (DIV_LUT_BITS - n);
    let denominator = (1 << DIV_LUT_BITS) + f;
    let numerator = 1 << (DIV_LUT_PREC_BITS + DIV_LUT_BITS);
    let factor = (numerator + denominator / 2) / denominator;
    (n + DIV_LUT_PREC_BITS, i64::from(factor))
}

impl Warp {
    /// scale_warp_model() followed by read_global_param(), in coded
    /// precision about each identity coefficient. Both roundings matter.
    fn derive(self, model: &Av2GlobalModel, distance: i32) -> Result<Self, DecodeError> {
        const INPUT_LIMIT: i32 = (1 << 22) - 1;
        let mut matrix = IDENTITY;
        let divisor = (self.distance != 0).then(|| resolve_divisor(self.distance.unsigned_abs()));
        for (i, output) in matrix.iter_mut().enumerate() {
            if model.is_rot_zoom && i >= 4 {
                continue;
            }
            let symbol = model.parameters[i].ok_or(DecodeError::InconsistentPicture)?;
            let max = Av2GlobalModel::parameter_max(i) as i32;
            let precision = if i < 2 {
                GM_TRANS_PREC_BITS
            } else {
                GM_ALPHA_PREC_BITS
            };
            let shift = WARPEDMODEL_PREC_BITS - precision;
            let predictor = divisor.map_or(0, |(div_shift, factor)| {
                let input = (self.matrix[i] - IDENTITY[i]).clamp(-INPUT_LIMIT, INPUT_LIMIT);
                let scaled = round_signed(i64::from(input) * factor, div_shift);
                let dist = i64::from(distance * self.distance.signum());
                let limit = i64::from(max);
                round_signed(scaled * dist, shift).clamp(-limit, limit) as i32
            });
            let value = symbol.recenter(2 * max + 1, predictor + max) - max;
            *output += value << shift;
        }
        let kind = if model.is_rot_zoom {
            matrix[4] = -matrix[3];
            matrix[5] = matrix[2];
            Kind::RotZoom
        } else {
            Kind::Affine
        };
        Ok(Self {
            kind,
            matrix,
            distance,
        })
    }
}

#[derive(Clone, Copy)]
struct Saved {
    hint: i32,
    count: usize,
    warps: [Warp; REFS_PER_FRAME as usize],
}

#[derive(Default)]
pub(super) struct History {
    slots: [Option<Saved>; NUM_REF_FRAMES],
}

/// Inferred controls in §5.18.9.1 that rav2d 0.4.4 reads explicitly.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Adjustments {
    pub(super) default_predictor: bool,
    pub(super) inferred_identity: u8,
}

/// A producer can reference a slot it will then overwrite. Resolve the
/// predictor first and commit the refreshed slots only after verification.
pub(super) struct Prepared<'a> {
    history: &'a mut History,
    picture: Saved,
    refresh: u16,
    predictor: Option<(u8, Option<u8>)>,
    pub(super) adjustments: Adjustments,
}

impl History {
    pub(super) fn prepare(&mut self, frame: &Av2CodedFrame) -> Result<Prepared<'_>, DecodeError> {
        let info = frame.info();
        let slots = info
            .reference_slots()
            .ok_or(DecodeError::MissingReference)?;
        let hint = info
            .display_order_hint()
            .ok_or(DecodeError::MissingReference)?;
        let refresh = info.refresh_mask().ok_or(DecodeError::MissingReference)?;
        let gm = info.global_motion.as_ref();
        if slots.len() > usize::from(REFS_PER_FRAME)
            || gm.is_some_and(|g| g.models.len() != slots.len())
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let source = |i: usize| {
            slots
                .get(i)
                .and_then(|&slot| self.slots.get(usize::from(slot)))
                .and_then(Option::as_ref)
                .ok_or(DecodeError::MissingReference)
        };
        let mut base = DEFAULT_WARP;
        if let Some(g) = gm
            && let Some(their) = g.their_ref
        {
            let parent = source(usize::from(g.our_ref))?;
            base = *parent.warps[..parent.count]
                .get(usize::from(their))
                .ok_or(DecodeError::MissingReference)?;
        }
        let mut adjustments = Adjustments {
            default_predictor: base.distance == 0 || (gm.is_some() && info.switch_header.is_some()),
            inferred_identity: 0,
        };
        let predictor = gm.map(|g| {
            if adjustments.default_predictor {
                (slots.len() as u8, None)
            } else {
                (g.our_ref, g.their_ref)
            }
        });
        let mut picture = Saved {
            hint,
            count: slots.len(),
            warps: [DEFAULT_WARP; REFS_PER_FRAME as usize],
        };
        for (i, warp) in picture.warps[..slots.len()].iter_mut().enumerate() {
            let reference = source(i)?;
            // §5.18.9.1 omits is_global for a restricted reference. Its
            // model is identity and cannot be selected as a later predictor.
            if info.restricted_references & (1 << i) != 0 {
                if gm.is_some() {
                    adjustments.inferred_identity |= 1 << i;
                }
                continue;
            }
            let distance = relative_distance(hint, reference.hint);
            if gm.is_some() && distance == 0 {
                adjustments.inferred_identity |= 1 << i;
            }
            *warp = match gm.and_then(|g| g.models[i].as_ref()) {
                Some(_) if distance == 0 => return Err(DecodeError::InconsistentPicture),
                Some(model) => base.derive(model, distance)?,
                None => Warp {
                    distance,
                    ..DEFAULT_WARP
                },
            };
        }
        Ok(Prepared {
            history: self,
            picture,
            refresh,
            predictor,
            adjustments,
        })
    }
}

impl Prepared<'_> {
    pub(super) fn verify(self, raw: &rav2d::Picture) -> Result<(), DecodeError> {
        let hdr = raw
            .frame_hdr
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?;
        if usize::from(hdr.n_ref_frames) != self.picture.count
            || self.predictor.is_some_and(|(our, their)| {
                our != hdr.gmv.r#ref || their.is_some_and(|r| r != hdr.gmv.refref)
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        for (actual, expected) in hdr
            .gmv
            .m
            .iter()
            .zip(&self.picture.warps)
            .take(self.picture.count)
        {
            if actual.wm_type as i8 != expected.kind as i8 || actual.matrix != expected.matrix {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        for (i, slot) in self.history.slots.iter_mut().enumerate() {
            if self.refresh & (1 << i) != 0 {
                *slot = Some(self.picture);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::Av2Subexp;

    fn residuals(symbols: [u16; 6]) -> Av2GlobalModel {
        Av2GlobalModel {
            is_rot_zoom: false,
            parameters: symbols.map(|symbol| Some(Av2Subexp { symbol })),
        }
    }

    #[test]
    fn affine_and_rotzoom_apply_signed_rounding_and_recenter_each_coefficient() {
        let mut coded = residuals([6, 5, 4, 3, 0, 0]);
        coded.is_rot_zoom = true;
        coded.parameters[4..].fill(None);
        let base = DEFAULT_WARP.derive(&coded, 2).unwrap();
        assert_eq!(base.kind, Kind::RotZoom);
        assert_eq!(base.matrix, [24576, -24576, 65664, -128, 128, 65664]);
        let zero = residuals([0; 6]);
        let forward = base.derive(&zero, 1).unwrap();
        let backward = base.derive(&zero, -1).unwrap();
        assert_eq!(forward.kind, Kind::Affine);
        assert_eq!(forward.matrix, [16384, -16384, 65600, -64, 64, 65600]);
        assert_eq!(backward.matrix, [-16384, 16384, 65472, 64, -64, 65472]);
        let reversed = Warp {
            distance: -2,
            ..base
        };
        assert_eq!(reversed.derive(&zero, 1).unwrap().matrix, backward.matrix);
        let coincident = Warp {
            distance: 0,
            ..base
        };
        assert_eq!(coincident.derive(&zero, 1).unwrap().matrix, IDENTITY);
    }

    #[test]
    fn divisor_table_rounding_and_both_clipping_steps_are_bounded() {
        assert_eq!(resolve_divisor(1), (9, 512));
        assert_eq!(resolve_divisor(3), (10, 341));
        assert_eq!(resolve_divisor(127), (15, 258));
        let zero = residuals([0; 6]);
        let warp = Warp {
            kind: Kind::Affine,
            matrix: [134209536, -134209536, 98240, -32704, 32704, 32832],
            distance: 1,
        };
        assert_eq!(
            warp.derive(&zero, 1).unwrap().matrix,
            [4194304, -4194304, 98240, -32704, 32704, 32832]
        );
        assert_eq!(warp.derive(&zero, 127).unwrap().matrix, warp.matrix);
    }

    #[test]
    fn mismatched_backend_matrix_cannot_refresh_a_reference() {
        let mut history = History::default();
        let picture = Saved {
            hint: 2,
            count: 1,
            warps: [DEFAULT_WARP; REFS_PER_FRAME as usize],
        };
        let mut raw = rav2d::Picture::default();
        let mut hdr = rav2d::FrameHeader {
            n_ref_frames: 1,
            ..Default::default()
        };
        hdr.gmv.m[0].matrix = IDENTITY;
        hdr.gmv.m[0].matrix[4] = 64;
        raw.frame_hdr = Some(hdr.into());
        let pending = Prepared {
            history: &mut history,
            picture,
            refresh: 0b101,
            predictor: None,
            adjustments: Adjustments::default(),
        };
        assert!(matches!(
            pending.verify(&raw),
            Err(DecodeError::InconsistentPicture)
        ));
        assert!(history.slots.iter().all(Option::is_none));
        std::sync::Arc::make_mut(raw.frame_hdr.as_mut().unwrap())
            .gmv
            .m[0]
            .matrix = IDENTITY;
        Prepared {
            history: &mut history,
            picture,
            refresh: 0b101,
            predictor: None,
            adjustments: Adjustments::default(),
        }
        .verify(&raw)
        .unwrap();
        assert_eq!(history.slots[0].unwrap().hint, 2);
        assert!(history.slots[1].is_none());
        assert_eq!(history.slots[2].unwrap().hint, 2);
    }
}
