//! VP9 §§6.4.16–20 and 6.5. The MV predictor is part of the syntax:
//! its magnitude determines whether an eighth-pel bit is present.
use super::{
    BLOCK_8X8, DecodeError, MiInfo, Model, Mv, boolean::Bool, modes::subblocks, syntax::Syntax,
    tables::MV_REF_BLOCKS, tiles::Picture,
};

const INTER: [[i8; 2]; 3] = [[-2, 1], [0, 2], [-1, -3]];
const CLASS: [[i8; 2]; 10] = [
    [0, 1],
    [-1, 2],
    [3, 4],
    [-2, -3],
    [5, 6],
    [-4, -5],
    [-6, 7],
    [8, 9],
    [-7, -8],
    [-9, -10],
];

#[derive(Default)]
struct Candidates {
    vectors: [Mv; 2],
    count: usize,
}

impl Candidates {
    fn push(&mut self, v: Mv) {
        if self.count == 0 || (self.count == 1 && v != self.vectors[0]) {
            self.vectors[self.count] = v;
            self.count += 1;
        }
    }
}

impl Mv {
    fn small(self) -> bool {
        self.row.abs() < 64 && self.col.abs() < 64
    }

    fn legal(self) -> bool {
        (-16383..16383).contains(&self.row) && (-16383..16383).contains(&self.col)
    }
}

struct Search<'a> {
    neighbors: [Option<&'a MiInfo>; 8],
    previous: Option<&'a MiInfo>,
    offsets: &'static [[i8; 2]; 8],
    sign: [bool; 4],
    min: Mv,
    max: Mv,
}

impl<'a> Search<'a> {
    fn context(&self) -> usize {
        let counter: u8 = self.neighbors[..2]
            .iter()
            .flatten()
            .map(|m| match m.y_mode {
                10 | 11 => 0,
                12 => 3,
                13 => 1,
                _ => 9,
            })
            .sum();
        match counter {
            0 => 2,
            1 | 4 => 3,
            2 => 4,
            3 => 1,
            6 => 0,
            18 => 6,
            _ => 5,
        }
    }

    fn references(&self, reference: u8, sub: Option<usize>) -> [Mv; 2] {
        let mut list = Candidates::default();
        let all = self.neighbors.iter().copied().chain([self.previous]);
        for (i, candidate) in all.clone().enumerate() {
            let Some(info) = candidate else { continue };
            if let Some(j) = info.ref_frame.iter().position(|&r| r == reference) {
                let index = match sub {
                    Some(index) if i < 2 => {
                        if self.offsets[i][1] == 0 {
                            2 | (index & 1)
                        } else {
                            1 | (index & 2)
                        }
                    }
                    _ => 3,
                };
                list.push(info.mv[j][index]);
                if list.count == 2 {
                    break;
                }
            }
        }
        if list.count < 2 {
            for info in all.flatten() {
                for (j, &r) in info.ref_frame.iter().enumerate() {
                    if r == 0 || r == reference || (j == 1 && info.mv[0][3] == info.mv[1][3]) {
                        continue;
                    }
                    let mut v = info.mv[j][3];
                    if self.sign[usize::from(r)] != self.sign[usize::from(reference)] {
                        v.row = -v.row;
                        v.col = -v.col;
                    }
                    list.push(v);
                }
                if list.count == 2 {
                    break;
                }
            }
        }
        list.vectors.map(|v| self.clamp(v, 128))
    }

    fn clamp(&self, v: Mv, border: i32) -> Mv {
        Mv {
            row: v.row.clamp(self.min.row - border, self.max.row + border),
            col: v.col.clamp(self.min.col - border, self.max.col + border),
        }
    }

    fn best(&self, reference: u8, allow_hp: bool) -> [Mv; 2] {
        self.references(reference, None).map(|mut v| {
            if !allow_hp || !v.small() {
                v.row = v.row / 2 * 2;
                v.col = v.col / 2 * 2;
            }
            self.clamp(v, (160 - 4) * 8)
        })
    }

    fn subblock(&self, mi: &MiInfo, list: usize, index: usize) -> [Mv; 2] {
        let adjacent = self.references(mi.ref_frame[list], Some(index));
        if index == 0 {
            return adjacent;
        }
        let mut selected = Candidates::default();
        if index == 3 {
            selected.push(mi.mv[list][2]);
            selected.push(mi.mv[list][1]);
        }
        selected.push(mi.mv[list][0]);
        for v in adjacent {
            selected.push(v);
        }
        selected.vectors
    }
}

impl Picture<'_> {
    pub fn inter_modes(
        &mut self,
        b: &mut Bool<'_>,
        x: usize,
        y: usize,
        mi: &mut MiInfo,
        adjacent: [Option<MiInfo>; 2],
        force_skip: bool,
    ) -> Result<(), DecodeError> {
        let f = Syntax::F;
        let offsets = &MV_REF_BLOCKS[usize::from(mi.size)];
        let neighbors = offsets.map(|[dy, dx]| {
            let row = y.checked_add_signed(isize::from(dy))?;
            let col = x.checked_add_signed(isize::from(dx))?;
            (row < self.rows && (self.tile_start..self.tile_end).contains(&col))
                .then(|| &self.grid[row * self.cols + col])
        });
        let (w, h) = mi.mi_size();
        let search = Search {
            neighbors,
            previous: self.previous.get(y * self.cols + x),
            offsets,
            sign: self.h.sign_bias(),
            min: Mv {
                row: -(y as i32) * 64,
                col: -(x as i32) * 64,
            },
            max: Mv {
                row: (self.rows as i32 - (y + h) as i32) * 64,
                col: (self.cols as i32 - (x + w) as i32) * 64,
            },
        };
        let ctx = search.context();
        let lists = if mi.ref_frame[1] == 0 { 1 } else { 2 };
        let mut best = [[Mv::default(); 2]; 2];
        for (i, dst) in best.iter_mut().enumerate().take(lists) {
            let r = mi.ref_frame[i];
            let slot = self.h.ref_frame_idx()[usize::from(r - 1)];
            self.used_slots |= 1 << slot;
            if !self.refs[usize::from(r - 1)]
                .as_ref()
                .is_some_and(|v| v.can_predict(self.h.width, self.h.height))
            {
                return Err(DecodeError::Scale);
            }
            *dst = search.best(r, self.h.high_precision);
        }
        if force_skip {
            if mi.size < BLOCK_8X8 {
                return Err(DecodeError::Motion { x: x * 8, y: y * 8 });
            }
            mi.y_mode = 12;
        } else if mi.size >= BLOCK_8X8 {
            mi.y_mode = 10 + b.choice(f.inter_mode, &INTER, &mut self.model.inter_mode[ctx]);
        }
        mi.interp_filter = self.h.interpolation.unwrap_or_else(|| {
            let [a, l] =
                adjacent.map(|m| m.filter(MiInfo::is_inter).map_or(3, |m| m.interp_filter));
            let index = if l == a || a == 3 {
                l
            } else if l == 3 {
                a
            } else {
                3
            };
            b.ordinal(f.interp_filter, &mut self.model.interp[usize::from(index)])
        });
        for sub in subblocks(mi.size) {
            b.scope(f.subblock, Some(sub.index as u32), |b| {
                if mi.size < BLOCK_8X8 {
                    mi.y_mode =
                        10 + b.choice(f.inter_mode, &INTER, &mut self.model.inter_mode[ctx]);
                }
                sub.assign(&mut mi.sub_modes, mi.y_mode);
                for (list, &pair) in best.iter().enumerate().take(lists) {
                    let v = match mi.y_mode {
                        10 | 11 => {
                            let candidates = if mi.size < BLOCK_8X8 {
                                search.subblock(mi, list, sub.index)
                            } else {
                                pair
                            };
                            candidates[usize::from(mi.y_mode - 10)]
                        }
                        12 => Mv::default(),
                        _ => b.scope(f.motion_vector, Some(list as u32), |b| {
                            self.model.read_mv(b, pair[0], self.h.high_precision)
                        }),
                    };
                    b.check()?;
                    if !v.legal() {
                        return Err(DecodeError::Motion { x: x * 8, y: y * 8 });
                    }
                    sub.assign(&mut mi.mv[list], v);
                }
                Ok::<_, DecodeError>(())
            })?;
        }
        Ok(())
    }
}

impl Model {
    fn read_mv(&mut self, b: &mut Bool<'_>, mut base: Mv, high_precision: bool) -> Mv {
        let hp = high_precision && base.small();
        let joint = b.ordinal(Syntax::F.mv_joint, &mut self.joint);
        for (i, dst) in [&mut base.row, &mut base.col].into_iter().enumerate() {
            if joint & (2 >> i) != 0 {
                *dst += b.scope(Syntax::F.mv_component, Some(i as u32), |b| {
                    self.delta(b, i, hp, high_precision)
                });
            }
        }
        base
    }

    fn delta(&mut self, b: &mut Bool<'_>, i: usize, hp: bool, high_precision: bool) -> i32 {
        let f = Syntax::F;
        let negative = b.binary(f.mv_sign, &mut self.sign[i]);
        let class = b.choice(f.mv_class, &CLASS, &mut self.class[i]);
        if high_precision && !hp {
            // §9.3.1: for a large predictor the HP bit is inferred as one.
            // §9.3.4 still counts that symbol when HP is enabled.
            if class == 0 {
                self.class0_hp[i].count(true);
            } else {
                self.hp[i].count(true);
            }
        }
        let (whole, fraction, fine) = if class == 0 {
            let bit = usize::from(b.binary(f.mv_class0_bit, &mut self.class0[i]));
            let fraction = b.ordinal(f.mv_class0_fr, &mut self.class0_fraction[i][bit]);
            let fine = !hp || b.binary(f.mv_class0_hp, &mut self.class0_hp[i]);
            (bit as i32, fraction, fine)
        } else {
            let mut whole = 1 << class;
            for (shift, p) in self.bits[i][..usize::from(class)].iter_mut().enumerate() {
                whole |= i32::from(b.binary(f.mv_bit, p)) << shift;
            }
            let fraction = b.ordinal(f.mv_fr, &mut self.fraction[i]);
            let fine = !hp || b.binary(f.mv_hp, &mut self.hp[i]);
            (whole, fraction, fine)
        };
        let magnitude = 8 * whole + 2 * i32::from(fraction) + i32::from(fine) + 1;
        if negative { -magnitude } else { magnitude }
    }
}

#[test]
fn inferred_hp_bit_participates_in_adaptation_without_a_read() {
    use crate::decode::boolean;
    use wire_codec::ByteReader;

    // Joint horizontal, positive class 0, integer 0, fraction 0.
    let bytes = [0x10, 0, 0, 0];
    let mut c = ByteReader::new(bytes.as_slice());
    let mut model = Model::default();
    let base = Mv { row: 64, col: 0 };
    let mv = boolean::partition(&mut c, Syntax::F.tile, Some(0), bytes.len(), |b| {
        Ok(model.read_mv(b, base, true))
    })
    .unwrap();
    assert_eq!(mv.col, 2);
    let p = &mut model.class0_hp[1];
    p.finish(Some((20, 128)));
    assert_eq!(p.value, 156);
}
