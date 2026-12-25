//! Flexible macroblock ordering, H.264 §8.2.2.
//!
//! Build the map once per coded picture. Following and counting addresses
//! within a slice are constant-time, even for sparse explicit groups.

use super::{DecodeError::Invalid, Geometry, Header, Result};
use crate::pps::{NumSliceGroupsMinus1Positive, SliceGroupMapTypeRelated};

#[derive(Clone, Copy, Default)]
struct Step {
    next: u32,
    left: u32,
    group: u8,
}

#[derive(Default)]
pub(super) struct Groups<'a> {
    definition: Option<&'a NumSliceGroupsMinus1Positive>,
    count_minus_one: u64,
    steps: Vec<Step>,
}

impl<'a> Groups<'a> {
    pub fn for_picture(first: &Header<'a>, geometry: Geometry) -> Result<Self> {
        let Some(definition) = &first.pps.num_slice_groups_minus1_positive else {
            return Ok(Self::default());
        };
        let width = geometry.stride();
        let field = first.syntax.field_pic_flag == Some(true);
        let count = geometry.count() >> usize::from(field);
        let single = field || first.sps.frame_mbs_only();
        let size = count >> usize::from(!single);
        let map = assign(
            definition,
            first.pps.num_slice_groups_minus1 as u8 + 1,
            width,
            size,
            first.syntax.slice_group_change_cycle,
        )?;
        let mut steps = vec![Step::default(); count];
        let mut last = [Step {
            next: count as u32,
            left: 0,
            group: 0,
        }; 8];
        for (i, step) in steps.iter_mut().enumerate().rev() {
            // (8-24)–(8-26). Non-adaptive frame coding still uses
            // vertical pairs, but their two addresses are a row apart.
            let unit = if single {
                i
            } else if geometry.mbaff {
                i / 2
            } else {
                i / (2 * width) * width + i % width
            };
            let tail = &mut last[usize::from(map[unit])];
            tail.group = map[unit];
            tail.left += 1;
            *step = *tail;
            tail.next = i as u32;
        }
        Ok(Self {
            definition: Some(definition),
            count_minus_one: first.pps.num_slice_groups_minus1,
            steps,
        })
    }

    pub fn check(&self, header: &Header<'_>) -> Result<()> {
        let next = header.pps.num_slice_groups_minus1_positive.as_ref();
        match (self.definition, next) {
            (None, None) => Ok(()),
            (Some(a), Some(b))
                if header.pps.num_slice_groups_minus1 == self.count_minus_one
                    && (std::ptr::eq(a, b) || a == b) =>
            {
                Ok(())
            }
            _ => Err(Invalid("slice groups changed within picture")),
        }
    }

    pub fn group(&self, address: usize) -> Option<u8> {
        self.steps.get(address).map(|step| step.group)
    }

    pub fn next(&self, address: usize) -> usize {
        self.steps
            .get(address)
            .map_or(address + 1, |v| v.next as usize)
    }

    pub fn remaining(&self, address: usize, count: usize) -> usize {
        self.steps
            .get(address)
            .map_or_else(|| count.saturating_sub(address), |v| v.left as usize)
    }
}

fn assign(
    definition: &NumSliceGroupsMinus1Positive,
    count: u8,
    width: usize,
    size: usize,
    cycle: Option<u64>,
) -> Result<Vec<u8>> {
    use SliceGroupMapTypeRelated::*;
    let mut map = vec![0; size];
    match &definition.slice_group_map_type_related {
        Type0(runs) => {
            let mut start = 0;
            for (id, &run) in runs.run_length_minus1.iter().enumerate().cycle() {
                let end = (start + run as usize + 1).min(size);
                map[start..end].fill(id as u8);
                if end == size {
                    break;
                }
                start = end;
            }
        }
        Type1 => {
            let groups = usize::from(count);
            for (i, unit) in map.iter_mut().enumerate() {
                *unit = ((i % width + (i / width * groups) / 2) % groups) as u8;
            }
        }
        Type2(foreground) => {
            map.fill(count - 1);
            // Lower group numbers take precedence in overlapping rectangles.
            for (id, rect) in foreground.items.iter().enumerate().rev() {
                let (a, b) = (rect.top_left as usize, rect.bottom_right as usize);
                for row in a / width..=b / width {
                    map[row * width + a % width..=row * width + b % width].fill(id as u8);
                }
            }
        }
        Type345(change) => {
            let reverse = change.slice_group_change_direction_flag;
            let rate = change.slice_group_change_rate_minus1 + 1;
            let cycle = cycle.ok_or(Invalid("missing slice group change cycle"))?;
            let units = (cycle * rate).min(size as u64) as usize;
            if definition.slice_group_map_type == 3 {
                box_out(&mut map, width, units, reverse);
            } else {
                let upper = if reverse { size - units } else { units };
                for (i, unit) in map.iter_mut().enumerate() {
                    let rank = if definition.slice_group_map_type == 4 {
                        i
                    } else {
                        (i % width) * (size / width) + i / width
                    };
                    *unit = u8::from((rank >= upper) ^ reverse);
                }
            }
        }
        Type6(explicit) => {
            for (unit, &id) in map.iter_mut().zip(&explicit.slice_group_id) {
                *unit = id as u8;
            }
        }
    }
    Ok(map)
}

// (8-20). Emit only the new edge of each expanding rectangle. Skipping
// clipped edges keeps even single-row or single-column maps linear.
fn box_out(map: &mut [u8], width: usize, mut left: usize, reverse: bool) {
    map.fill(1);
    if left == 0 {
        return;
    }
    let height = map.len() / width;
    let x = (width - usize::from(reverse)) / 2;
    let y = (height - usize::from(reverse)) / 2;
    let (mut x0, mut x1, mut y0, mut y1) = (x, x, y, y);
    map[y * width + x] = 0;
    left -= 1;
    while left > 0 {
        for turn in 0..4 {
            let side = if reverse { 3 - turn } else { turn };
            let (start, length, step) = match side {
                0 if x0 > 0 => {
                    x0 -= 1;
                    (y0 * width + x0, y1 - y0 + 1, width)
                }
                1 if y0 > 0 => {
                    y0 -= 1;
                    (y0 * width + x0, x1 - x0 + 1, 1)
                }
                2 if x1 + 1 < width => {
                    x1 += 1;
                    (y0 * width + x1, y1 - y0 + 1, width)
                }
                3 if y1 + 1 < height => {
                    y1 += 1;
                    (y1 * width + x0, x1 - x0 + 1, 1)
                }
                _ => continue,
            };
            let backwards = matches!(side, 0 | 3) ^ reverse;
            for i in 0..length.min(left) {
                let offset = if backwards { length - 1 - i } else { i };
                map[start + offset * step] = 0;
            }
            left = left.saturating_sub(length);
            if left == 0 {
                return;
            }
        }
    }
}
