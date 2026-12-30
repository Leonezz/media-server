//! Recursive partition decisions and coding blocks (AV1 §§5.11.4–5).
use wire_codec::WireSchema;

use super::{Leaf, Result, TileError, cdf::Model, state::Reader};

wire_codec::value_table! {
    PartitionType, "av1.partition", media_standards::AV1, "6.10.4",
    [
        (Exact(0), Assigned, "PARTITION_NONE", "Code one square block."),
        (Exact(1), Assigned, "PARTITION_HORZ", "Split into top and bottom halves."),
        (Exact(2), Assigned, "PARTITION_VERT", "Split into left and right halves."),
        (Exact(3), Assigned, "PARTITION_SPLIT", "Partition four square children recursively."),
        (Exact(4), Assigned, "PARTITION_HORZ_A", "Split only the top half into two squares."),
        (Exact(5), Assigned, "PARTITION_HORZ_B", "Split only the bottom half into two squares."),
        (Exact(6), Assigned, "PARTITION_VERT_A", "Split only the left half into two squares."),
        (Exact(7), Assigned, "PARTITION_VERT_B", "Split only the right half into two squares."),
        (Exact(8), Assigned, "PARTITION_HORZ_4", "Split into four equal rows."),
        (Exact(9), Assigned, "PARTITION_VERT_4", "Split into four equal columns."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(
    partition_node,
    doc = "Recursive partition decision node group for a square region (>= 8x8) within frame bounds, indexed by (y * mi_cols + x) * 6 + log2(side_in_4x4), containing partition, split_or_horz, or split_or_vert."
)]
#[wire_scope(
    block,
    doc = "Leaf coding block syntax group, indexed by top-left 4x4 MI raster offset y * mi_cols + x, containing block mode/prediction syntax and residual transform scopes."
)]
#[wire_transient(
    partition,
    values = PartitionType,
    doc = "Adaptive symbol selecting the interior block partition (0 = none, 1 = horz, 2 = vert, 3 = split, 4-7 = T-splits, 8-9 = 4-way horz/vert, depending on block size)."
)]
#[wire_transient(
    split_or_horz,
    domain = Flag,
    doc = "Non-adaptive binary arithmetic flag at the bottom frame boundary (derived from the partition CDF without updating it). False selects horizontal split and true selects quad-split."
)]
#[wire_transient(
    split_or_vert,
    domain = Flag,
    doc = "Non-adaptive binary arithmetic flag at the right frame boundary (derived from the partition CDF without updating it). False selects vertical split and true selects quad-split."
)]
struct Partition;

impl Reader<'_> {
    pub(super) fn partition(&mut self, x: usize, y: usize, side: usize) -> Result<()> {
        if x >= self.h.mi_cols || y >= self.h.mi_rows {
            return Ok(());
        }
        if side == 1 {
            return self.block(x, y, 1, 1, 0);
        }
        let half = side / 2;
        let quarter = side / 4;
        let has_cols = x + half < self.h.mi_cols;
        let has_rows = y + half < self.h.mi_rows;
        let part = if has_cols || has_rows {
            // A stable address includes size because successive SPLITs can
            // begin at exactly the same MI. Keep groups independently pageable.
            let address = (y * self.h.mi_cols + x) * 6 + side.ilog2() as usize;
            self.scope(Partition::F.partition_node, address, |reader| {
                reader.partition_type(x, y, side, has_cols, has_rows)
            })?
        } else {
            3
        };
        let depth = (self.sb.ilog2() - side.ilog2()) as usize;
        self.path[depth] = part;
        self.path[depth + 1..].fill(u8::MAX);
        match part {
            0 => self.block(x, y, side, side, part)?,
            1 => {
                self.block(x, y, side, half, part)?;
                if has_rows {
                    self.block(x, y + half, side, half, part)?;
                }
            }
            2 => {
                self.block(x, y, half, side, part)?;
                if has_cols {
                    self.block(x + half, y, half, side, part)?;
                }
            }
            3 => {
                for dy in [0, half] {
                    for dx in [0, half] {
                        self.partition(x + dx, y + dy, half)?;
                    }
                }
            }
            4 => {
                self.block(x, y, half, half, part)?;
                self.block(x + half, y, half, half, part)?;
                self.block(x, y + half, side, half, part)?;
            }
            5 => {
                self.block(x, y, side, half, part)?;
                self.block(x, y + half, half, half, part)?;
                self.block(x + half, y + half, half, half, part)?;
            }
            6 => {
                self.block(x, y, half, half, part)?;
                self.block(x, y + half, half, half, part)?;
                self.block(x + half, y, half, side, part)?;
            }
            7 => {
                self.block(x, y, half, side, part)?;
                self.block(x + half, y, half, half, part)?;
                self.block(x + half, y + half, half, half, part)?;
            }
            8 | 9 => {
                for n in 0..4 {
                    let offset = n * quarter;
                    if part == 8 && y + offset < self.h.mi_rows {
                        self.block(x, y + offset, side, quarter, part)?;
                    } else if part == 9 && x + offset < self.h.mi_cols {
                        self.block(x + offset, y, quarter, side, part)?;
                    }
                }
            }
            _ => return Err(TileError::Invalid("unknown AV1 partition")),
        }
        Ok(())
    }

    fn partition_type(
        &mut self,
        x: usize,
        y: usize,
        side: usize,
        cols: bool,
        rows: bool,
    ) -> Result<u8> {
        let f = &Partition::F;
        let [left, above] = self.neighbors(x, y);
        let context = 2 * usize::from(left.is_some_and(|b| b.h4() < side))
            + usize::from(above.is_some_and(|b| b.w4() < side));
        let table = match side {
            2 => Model::PartitionW8,
            4 => Model::PartitionW16,
            8 => Model::PartitionW32,
            16 => Model::PartitionW64,
            _ => Model::PartitionW128,
        };
        if cols && rows {
            self.r.symbol(f.partition, table, context)
        } else {
            let field = if cols {
                f.split_or_horz
            } else {
                f.split_or_vert
            };
            let split = self.r.edge_split(field, table, context, cols)?;
            Ok(if split {
                3
            } else if cols {
                1
            } else {
                2
            })
        }
    }

    fn block(&mut self, x: usize, y: usize, w: usize, h: usize, part: u8) -> Result<()> {
        let bounds = &self.out.bounds;
        let chroma = self.planes > 1
            && (self.sx == 0 || w > 1 || x % 2 == 1)
            && (self.sy == 0 || h > 1 || y % 2 == 1);
        let mut b = Leaf {
            x: (4 * x) as u16,
            y: (4 * y) as u16,
            width: (4 * w) as u8,
            height: (4 * h) as u8,
            tile: bounds.index as u16,
            group: self.out.group as u16,
            path: self.path,
            partition: part,
            chroma,
            available: [
                [x > bounds.mi_col_start, y > bounds.mi_row_start],
                [
                    chroma && x > bounds.mi_col_start + self.sx * usize::from(w == 1),
                    chroma && y > bounds.mi_row_start + self.sy * usize::from(h == 1),
                ],
            ],
            ref_frame: [0, -1],
            ..Leaf::default()
        };
        self.charge::<Leaf>(1)?;
        self.scope(Partition::F.block, y * self.h.mi_cols + x, |reader| {
            let bit = reader.r.position();
            let predicted = reader.read_modes(&mut b)?;
            let start = reader.out.transforms.len();
            b.transforms.start = start;
            reader.residual(&b)?;
            b.transforms = start..reader.out.transforms.len();
            b.syntax = Leaf::block_span(bit..reader.r.position());
            let id = reader.out.blocks.len() as u32 + 1;
            reader.fill(x, y, w, h, |cell| {
                cell.block = id;
                cell.segment_predicted = predicted;
            });
            reader.out.blocks.push(b);
            Ok(())
        })
    }
}
