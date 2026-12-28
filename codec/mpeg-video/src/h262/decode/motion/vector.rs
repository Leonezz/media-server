//! Motion vector decoding in half-sample units (H.262 §7.6.3).
use super::super::grid::Parity;
use crate::{
    VideoError, VideoResult,
    h262::{
        codes::FCode,
        slice::{Axis, Differential, MotionVector},
    },
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::h262::decode) struct Vector {
    pub x: i32,
    pub y: i32,
}

impl Vector {
    // The stored PMV is in frame units even when the coded vertical
    // component of a frame picture predicts a field. DIV floors here.
    pub(super) fn advance(
        &mut self,
        vector: MotionVector,
        codes: [FCode; 2],
        field_in_frame: bool,
    ) -> VideoResult<Self> {
        let (x, px) = component(self.x, vector.axis[0], codes[0], false)?;
        let (y, py) = component(self.y, vector.axis[1], codes[1], field_in_frame)?;
        *self = Self { x: px, y: py };
        Ok(Self { x, y })
    }

    /// Tables 7-11 and 7-12. A one-field interval applies to field pictures
    /// and the first output field of a frame. The other interval is three.
    pub(super) fn opposite(
        self,
        target: Parity,
        first: Option<Parity>,
        delta: [Differential; 2],
    ) -> Self {
        let m = if first.is_some_and(|p| p != target) {
            3
        } else {
            1
        };
        let scale = |v: i32, d: Differential| {
            let value = v * m;
            // H.262's // rounds half away from zero, unlike DIV and /.
            (value + value.signum()) / 2
                + match d {
                    Differential::MinusOne => -1,
                    Differential::Zero => 0,
                    Differential::PlusOne => 1,
                }
        };
        Self {
            x: scale(self.x, delta[0]),
            y: scale(self.y, delta[1])
                + match target {
                    Parity::Top => -1,
                    Parity::Bottom => 1,
                },
        }
    }
}

fn component(
    predictor: i32,
    axis: Axis,
    code: FCode,
    field_in_frame: bool,
) -> VideoResult<(i32, i32)> {
    let width = code.residual_bits()?;
    let f = 1i32 << width;
    let half = 16 * f;
    let low = -half;
    let high = half - 1;
    let motion = i32::from(axis.motion_code.value());
    let delta = if motion == 0 || f == 1 {
        motion
    } else {
        let residual = axis.motion_residual.ok_or(VideoError::Missing {
            syntax: "motion_residual",
        })?;
        motion.signum() * ((motion.abs() - 1) * f + i32::from(residual) + 1)
    };
    if !(low..=high).contains(&delta) {
        return Err(VideoError::MotionRange {
            value: delta,
            low,
            high,
        });
    }
    let factor = if field_in_frame { 2 } else { 1 };
    let predicted = predictor.div_euclid(factor);
    let value = (predicted + delta - low).rem_euclid(2 * half) + low;
    let next = value * factor;
    if !(low..=high).contains(&next) {
        return Err(VideoError::MotionRange {
            value: next,
            low,
            high,
        });
    }
    Ok((value, next))
}

// The three distinct roundings in §§4.1 and 7.6 are deliberate.
#[cfg(test)]
mod tests {
    use super::*;
    use Differential::{MinusOne, PlusOne, Zero};

    #[test]
    fn dual_prime_distance_and_vertical_offset_depend_on_output_order() {
        let v = Vector { x: -3, y: 5 };
        assert_eq!(
            v.opposite(Parity::Top, None, [Zero, Zero]),
            Vector { x: -2, y: 2 }
        );
        assert_eq!(
            v.opposite(Parity::Bottom, None, [Zero, Zero]),
            Vector { x: -2, y: 4 }
        );
        assert_eq!(
            v.opposite(Parity::Top, Some(Parity::Bottom), [PlusOne, MinusOne]),
            Vector { x: -4, y: 6 }
        );
        assert_eq!(
            v.opposite(Parity::Bottom, Some(Parity::Top), [MinusOne, PlusOne]),
            Vector { x: -6, y: 10 }
        );
        assert_eq!(
            v.opposite(Parity::Top, Some(Parity::Top), [Zero, Zero]),
            Vector { x: -2, y: 2 }
        );
    }
}
