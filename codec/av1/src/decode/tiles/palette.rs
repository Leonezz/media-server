//! Screen-content palette prediction (§§5.11.46, 5.11.49–50).
use wire_codec::WireSchema;

use super::{Leaf, Palette, Result, cdf::Model, state::Reader};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    has_palette_y,
    domain = Flag,
    doc = "Enables a luma palette in DC mode with screen content tools. Eligible blocks have at least 64 pixels and neither dimension exceeds 64."
)]
#[wire_transient(
    has_palette_uv,
    domain = Flag,
    doc = "Adaptive flag for eligible DC-mode chroma intra blocks enabling U/V palette coding."
)]
#[wire_transient(
    palette_size_y_minus_2,
    domain = Numeric,
    doc = "Adaptive symbol (0-6) specifying two less than the number of luma palette colors (2-8) when has_palette_y is true."
)]
#[wire_transient(
    palette_size_uv_minus_2,
    domain = Numeric,
    doc = "Adaptive symbol (0-6) specifying two less than the number of chroma palette colors (2-8) when has_palette_uv is true."
)]
#[wire_transient(
    use_palette_color_cache_y,
    domain = Flag,
    doc = "Equiprobable bypass bit repeated per unique neighbor-cached luma palette color (until the palette is full), selecting whether to reuse that cached color."
)]
#[wire_transient(
    use_palette_color_cache_u,
    domain = Flag,
    doc = "Equiprobable bypass bit repeated per unique neighbor-cached U-plane palette color (until the palette is full), selecting whether to reuse that cached color."
)]
#[wire_transient(
    palette_colors_y,
    domain = Numeric,
    doc = "Bit-depth equiprobable bypass literal giving the first uncached luma palette color when cached colors do not fill the luma palette."
)]
#[wire_transient(
    palette_colors_u,
    domain = Numeric,
    doc = "Bit-depth equiprobable bypass literal giving the first uncached U-plane palette color when cached colors do not fill the U palette."
)]
#[wire_transient(
    palette_colors_v,
    domain = Numeric,
    doc = "Bit-depth equiprobable bypass literal giving the first V-plane palette color when delta-coded, or each V palette color directly when delta_encode_palette_colors_v is false."
)]
#[wire_transient(
    palette_num_extra_bits_y,
    domain = Numeric,
    doc = "2-bit equiprobable bypass literal setting the initial bit width (bit_depth - 3 + value) for subsequent palette_delta_y literals."
)]
#[wire_transient(
    palette_num_extra_bits_u,
    domain = Numeric,
    doc = "2-bit equiprobable bypass literal setting the initial bit width (bit_depth - 3 + value) for subsequent palette_delta_u literals."
)]
#[wire_transient(
    palette_num_extra_bits_v,
    domain = Numeric,
    doc = "2-bit equiprobable bypass literal setting the bit width (bit_depth - 4 + value) for subsequent palette_delta_v literals when V colors are delta-coded."
)]
#[wire_transient(
    palette_delta_y,
    domain = Numeric,
    doc = "Equiprobable bypass literal repeated per remaining uncached luma color, encoding one less than the positive increment above the previous color (width shrinks as remaining range narrows)."
)]
#[wire_transient(
    palette_delta_u,
    domain = Numeric,
    doc = "Equiprobable bypass literal repeated per remaining uncached U-plane color, encoding the non-negative increment above the previous color (width shrinks as remaining range narrows)."
)]
#[wire_transient(
    palette_delta_v,
    domain = Numeric,
    doc = "Equiprobable bypass literal repeated per remaining V-plane palette color when delta-coded, giving the magnitude added modulo 2^bit_depth after optional sign inversion."
)]
#[wire_transient(
    delta_encode_palette_colors_v,
    domain = Flag,
    doc = "Equiprobable bypass bit selecting delta coding (true) or direct per-entry coding (false) for the V-plane palette colors."
)]
#[wire_transient(
    palette_delta_sign_bit_v,
    domain = Flag,
    doc = "Equiprobable bypass sign bit following a nonzero palette_delta_v (false = positive, true = negative)."
)]
#[wire_transient(
    color_index_map_y,
    domain = Numeric,
    doc = "Non-symmetric unsigned bypass code in 0..palette_size_y giving the top-left sample's luma palette index."
)]
#[wire_transient(
    color_index_map_uv,
    domain = Numeric,
    doc = "Non-symmetric unsigned bypass code in 0..palette_size_uv giving the top-left sample's shared U/V palette index."
)]
#[wire_transient(
    palette_color_idx_y,
    domain = Contextual,
    doc = "Adaptive symbol (0..palette_size_y) repeated along anti-diagonals for remaining in-frame luma samples, selecting the rank in the neighbor-ordered luma palette."
)]
#[wire_transient(
    palette_color_idx_uv,
    domain = Contextual,
    doc = "Adaptive symbol (0..palette_size_uv) repeated along anti-diagonals for remaining in-frame chroma samples, selecting the rank in the neighbor-ordered U/V palette."
)]
struct Colors;

const COLOR_MODELS: [[Model; 7]; 2] = [
    [
        Model::PaletteSize2YColor,
        Model::PaletteSize3YColor,
        Model::PaletteSize4YColor,
        Model::PaletteSize5YColor,
        Model::PaletteSize6YColor,
        Model::PaletteSize7YColor,
        Model::PaletteSize8YColor,
    ],
    [
        Model::PaletteSize2UvColor,
        Model::PaletteSize3UvColor,
        Model::PaletteSize4UvColor,
        Model::PaletteSize5UvColor,
        Model::PaletteSize6UvColor,
        Model::PaletteSize7UvColor,
        Model::PaletteSize8UvColor,
    ],
];

impl Reader<'_> {
    pub(super) fn palette_mode(&mut self, b: &mut Leaf) -> Result<()> {
        let f = &Colors::F;
        let size = (b.w4() * b.h4()).ilog2() as usize - 2;
        for plane in 0..=usize::from(b.chroma) {
            if b.modes[plane] != 0 {
                continue;
            }
            let enabled = if plane == 0 {
                let present = self
                    .neighbors(b.col(), b.row())
                    .iter()
                    .flatten()
                    .filter(|n| n.palette[0] > 0)
                    .count();
                self.r
                    .flag(f.has_palette_y, Model::PaletteYMode, size * 3 + present)?
            } else {
                self.r.flag(
                    f.has_palette_uv,
                    Model::PaletteUvMode,
                    usize::from(b.palette[0] != 0),
                )?
            };
            if !enabled {
                continue;
            }
            let size_field = [f.palette_size_y_minus_2, f.palette_size_uv_minus_2][plane];
            let count = 2 + self.r.symbol(
                size_field,
                [Model::PaletteYSize, Model::PaletteUvSize][plane],
                size,
            )?;
            b.palette[plane] = count;
            if b.palette_data.is_none() {
                self.charge::<Palette>(1)?;
                b.palette_data = Some(Box::default());
            }
            let colors = self.read_colors(b, plane, count as usize)?;
            let palette = b.palette_data.as_mut().expect("initialized palette");
            palette.colors[plane] = colors;
            if plane == 1 {
                self.read_v_colors(&mut palette.colors[2][..count as usize])?;
            }
        }
        Ok(())
    }

    fn read_colors(&mut self, b: &Leaf, p: usize, count: usize) -> Result<[u16; 8]> {
        let f = &Colors::F;
        let depth = self.seq.color_config.bit_depth.as_u8() as usize;
        let max = (1u16 << depth) - 1;
        let mut pool = [0u16; 16];
        let mut available = 0;
        for (i, neighbor) in self.neighbors(b.col(), b.row()).into_iter().enumerate() {
            if i == 1 && b.row().is_multiple_of(16) {
                continue;
            }
            if let Some(n) = neighbor
                && let Some(source) = &n.palette_data
            {
                let len = n.palette[p] as usize;
                pool[available..available + len].copy_from_slice(&source.colors[p][..len]);
                available += len;
            }
        }
        pool[..available].sort_unstable();
        let mut colors = [0u16; 8];
        let mut next = 0;
        for i in 0..available {
            if next == count {
                break;
            }
            if i != 0 && pool[i] == pool[i - 1] {
                continue;
            }
            if self
                .r
                .bit([f.use_palette_color_cache_y, f.use_palette_color_cache_u][p])?
            {
                colors[next] = pool[i];
                next += 1;
            }
        }
        if next < count {
            colors[next] = self
                .r
                .literal([f.palette_colors_y, f.palette_colors_u][p], depth)?
                as u16;
            next += 1;
        }
        if next < count {
            let field = [f.palette_num_extra_bits_y, f.palette_num_extra_bits_u][p];
            let mut bits = depth - 3 + self.r.literal(field, 2)? as usize;
            for i in next..count {
                let delta = self
                    .r
                    .literal([f.palette_delta_y, f.palette_delta_u][p], bits)?
                    as u16;
                colors[i] = (colors[i - 1] + delta + u16::from(p == 0)).min(max);
                let range = max - colors[i] + p as u16;
                let ceil = u16::BITS - range.saturating_sub(1).leading_zeros();
                bits = bits.min(ceil as usize);
            }
        }
        colors[..count].sort_unstable();
        Ok(colors)
    }

    fn read_v_colors(&mut self, colors: &mut [u16]) -> Result<()> {
        let f = &Colors::F;
        let depth = self.seq.color_config.bit_depth.as_u8() as usize;
        if self.r.bit(f.delta_encode_palette_colors_v)? {
            let bits = depth - 4 + self.r.literal(f.palette_num_extra_bits_v, 2)? as usize;
            colors[0] = self.r.literal(f.palette_colors_v, depth)? as u16;
            for i in 1..colors.len() {
                let mut delta = self.r.literal(f.palette_delta_v, bits)? as i32;
                if delta != 0 && self.r.bit(f.palette_delta_sign_bit_v)? {
                    delta = -delta;
                }
                colors[i] = (i32::from(colors[i - 1]) + delta).rem_euclid(1 << depth) as u16;
            }
        } else {
            for color in colors {
                *color = self.r.literal(f.palette_colors_v, depth)? as u16;
            }
        }
        Ok(())
    }

    pub(super) fn palette_tokens(&mut self, b: &mut Leaf) -> Result<()> {
        let f = &Colors::F;
        for (p, count) in b.palette.into_iter().enumerate() {
            if count == 0 {
                continue;
            }
            let (sx, sy) = self.subsampling(p);
            let w = (usize::from(b.width) >> sx).max(4);
            let h = (usize::from(b.height) >> sy).max(4);
            let cols = w.min((self.h.mi_cols * 4 - usize::from(b.x)) >> sx).max(4);
            let rows = h.min((self.h.mi_rows * 4 - usize::from(b.y)) >> sy).max(4);
            self.charge::<u8>(w * h)?;
            let mut indices = vec![0; w * h];
            indices[0] = self
                .r
                .ns([f.color_index_map_y, f.color_index_map_uv][p], count.into())?
                as u8;
            let table = COLOR_MODELS[p][count as usize - 2];
            let field = [f.palette_color_idx_y, f.palette_color_idx_uv][p];
            for d in 1..rows + cols - 1 {
                for x in (d.saturating_sub(rows - 1)..=d.min(cols - 1)).rev() {
                    let y = d - x;
                    let (order, context) = color_order(&indices, w, x, y);
                    let rank = self.r.symbol(field, table, context)?;
                    indices[y * w + x] = order[rank as usize];
                }
            }
            for row in indices[..rows * w].chunks_exact_mut(w) {
                let last = row[cols - 1];
                row[cols..].fill(last);
            }
            for y in rows..h {
                indices.copy_within((rows - 1) * w..rows * w, y * w);
            }
            b.palette_data.as_mut().expect("palette mode").indices[p] = indices;
        }
        Ok(())
    }
}

fn color_order(indices: &[u8], stride: usize, x: usize, y: usize) -> ([u8; 8], usize) {
    let mut scores = [0u8; 8];
    let i = y * stride + x;
    if x > 0 {
        scores[indices[i - 1] as usize] += 2;
    }
    if y > 0 {
        scores[indices[i - stride] as usize] += 2;
    }
    if x > 0 && y > 0 {
        scores[indices[i - stride - 1] as usize] += 1;
    }
    let mut order = [0, 1, 2, 3, 4, 5, 6, 7];
    order.sort_unstable_by_key(|&c| (5 - scores[c as usize], c));
    // The hash is 2 * sum(scores) - max(scores). A lone top/left
    // neighbor maps to 0. Otherwise the total is 5 and the max is 2..5.
    let context = if x == 0 || y == 0 {
        0
    } else {
        scores[order[0] as usize] as usize - 1
    };
    (order, context)
}
