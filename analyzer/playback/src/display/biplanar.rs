//! A borrowed hardware image for display. Keep the mapping alive only for
//! the conversion and never publish system memory as native probe evidence.
use analyzer_core::FrameId;

use super::{DisplayBounds, DisplaySurface};
use crate::{ColorConversion, DisplayMapping};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneFormat {
    Nv12,
    P010Le,
    P012Le,
}

impl PlaneFormat {
    pub fn depth(self) -> u8 {
        match self {
            Self::Nv12 => 8,
            Self::P010Le => 10,
            Self::P012Le => 12,
        }
    }

    pub fn bytes_per_code(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010Le | Self::P012Le => 2,
        }
    }

    /// P010 and P012 store each code in the high bits of a little-endian word.
    pub fn padding_bits(self) -> u8 {
        (self.bytes_per_code() * 8) as u8 - self.depth()
    }
}

struct Plane<'a> {
    bytes: &'a [u8],
    stride: usize,
}

impl<'a> Plane<'a> {
    fn new((bytes, stride): (&'a [u8], usize), row_bytes: usize, rows: usize) -> Option<Self> {
        let len = (rows.checked_sub(1)?)
            .checked_mul(stride)?
            .checked_add(row_bytes)?;
        (row_bytes <= stride && len <= bytes.len()).then_some(Self { bytes, stride })
    }

    fn row(&self, y: usize) -> &[u8] {
        &self.bytes[y * self.stride..]
    }
}

enum ChromaGrid {
    Frame,
    InterleavedFields,
}

/// 4:2:0 with independent byte strides for Y and interleaved CbCr.
pub struct BiPlanar420<'a> {
    format: PlaneFormat,
    size: [u32; 2],
    y: Plane<'a>,
    uv: Plane<'a>,
    grid: ChromaGrid,
    full_range: Option<bool>,
}

impl<'a> BiPlanar420<'a> {
    pub fn new(
        format: PlaneFormat,
        size: [u32; 2],
        luma: (&'a [u8], usize),
        chroma: (&'a [u8], usize),
    ) -> Option<Self> {
        let [w, h] = size.map(|n| n as usize);
        if w == 0 || h == 0 {
            return None;
        }
        let bytes = format.bytes_per_code();
        Some(Self {
            format,
            size,
            full_range: None,
            grid: ChromaGrid::Frame,
            y: Plane::new(luma, w.checked_mul(bytes)?, h)?,
            uv: Plane::new(chroma, w.div_ceil(2).checked_mul(2 * bytes)?, h.div_ceil(2))?,
        })
    }

    /// Both fields must have complete pairs of luma rows per chroma row.
    pub fn with_interleaved_fields(mut self) -> Option<Self> {
        if !self.size[1].is_multiple_of(4) {
            return None;
        }
        self.grid = ChromaGrid::InterleavedFields;
        Some(self)
    }

    /// A driver may expose a range different from the coded signal.
    /// Only accept it when it agrees or fills a missing declaration.
    pub fn with_range(mut self, full_range: Option<bool>) -> Self {
        self.full_range = full_range;
        self
    }

    pub fn render(
        &self,
        record: FrameId,
        color: ColorConversion,
        bounds: DisplayBounds,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<DisplaySurface> {
        if cancelled()
            || color.mapping() == DisplayMapping::Approximate
            || self
                .full_range
                .zip(color.effective().full_range)
                .is_some_and(|(a, b)| a != b)
        {
            return None;
        }
        let [width, height] = self.size;
        let (w, h) = bounds.fit(width, height)?;
        let renderer = color
            .renderer_with_default_range(self.format.depth(), self.full_range.unwrap_or(false));
        // Match the Metal sampling position in luma coordinates before
        // subsampling chroma. Output area is bounded by DisplayBounds.
        let center = |i: u32, input: u32, output: u32| {
            ((2 * u64::from(i) + 1) * u64::from(input) / (2 * u64::from(output))) as usize
        };
        let sample = |row: &[u8], i: usize| match self.format {
            PlaneFormat::Nv12 => u16::from(row[i]),
            PlaneFormat::P010Le | PlaneFormat::P012Le => {
                u16::from_le_bytes([row[2 * i], row[2 * i + 1]]) >> self.format.padding_bits()
            }
        };
        let mut pixels = Vec::with_capacity((w * h * 4) as usize);
        for py in 0..h {
            if cancelled() {
                return None;
            }
            let y = center(py, height, h);
            let luma = self.y.row(y);
            let chroma = self.uv.row(match self.grid {
                ChromaGrid::Frame => y / 2,
                ChromaGrid::InterleavedFields => crate::frame::field_chroma_row(y),
            });
            for px in 0..w {
                let x = center(px, width, w);
                let c = x & !1;
                let (r, g, b) =
                    renderer.rgb([sample(luma, x), sample(chroma, c), sample(chroma, c + 1)]);
                pixels.extend_from_slice(&[b, g, r, 255]);
            }
        }
        DisplaySurface::from_bgra(record, w, h, pixels)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DefaultMatrix;
    use analyzer_core::VideoColor;

    const ID: FrameId = FrameId(19);

    fn color() -> ColorConversion {
        ColorConversion::new(VideoColor::new(1, 1, 1, false), DefaultMatrix::Bt709)
    }

    #[test]
    fn strided_odd_nv12_uses_the_center_of_each_output_pixel() {
        let y = [16, 72, 235, 1, 1, 80, 150, 170, 2, 2, 95, 190, 210];
        let uv = [128, 128, 90, 121, 13, 14, 150, 144, 128, 128];
        let source = BiPlanar420::new(PlaneFormat::Nv12, [3, 3], (&y, 5), (&uv, 6)).unwrap();
        let (w, h, bytes) = source
            .render(ID, color(), DisplayBounds::new(2, 2), &mut || false)
            .unwrap()
            .into_bgra();
        assert_eq!((w, h), (2, 2));
        let mut expected = Vec::new();
        for v in [
            [16, 128, 128],
            [235, 90, 121],
            [95, 150, 144],
            [210, 128, 128],
        ] {
            let (r, g, b) = color().renderer(8).rgb(v);
            expected.extend([b, g, r, 255]);
        }
        assert_eq!(bytes, expected);
        assert_eq!(&bytes[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn field_chroma_follows_the_selected_luma_row_even_when_scaling() {
        let luma = [128; 24];
        let uv = [48, 128, 0, 94, 128, 0, 152, 128, 0, 207, 128, 0];
        let source = |h| {
            BiPlanar420::new(PlaneFormat::Nv12, [2, h], (&luma, 3), (&uv, 3))
                .unwrap()
                .with_interleaved_fields()
        };
        assert!(source(6).is_none());
        let image = source(8).unwrap();
        for (height, rows) in [
            (8, &[48, 94, 48, 94, 152, 207, 152, 207][..]),
            (4, &[94, 94, 207, 207][..]),
        ] {
            let (w, h, pixels) = image
                .render(ID, color(), DisplayBounds::new(2, height), &mut || false)
                .unwrap()
                .into_bgra();
            assert_eq!(h, height);
            for (row, &cb) in pixels.chunks_exact(4 * w as usize).zip(rows) {
                let (r, g, b) = color().renderer(8).rgb([128, cb, 128]);
                assert!(row.as_chunks::<4>().0.iter().all(|p| *p == [b, g, r, 255]));
            }
        }
    }

    #[test]
    fn p010_uses_little_endian_high_bits_and_the_indexed_hdr_signal() {
        let codes = |values: &[u16]| {
            values
                .iter()
                .flat_map(|v| ((v << 6) | 0x2f).to_le_bytes())
                .collect::<Vec<_>>()
        };
        let y = codes(&[64, 132, 640, 940]);
        let uv = codes(&[550, 482]);
        let source = BiPlanar420::new(PlaneFormat::P010Le, [2, 2], (&y, 4), (&uv, 4)).unwrap();
        for transfer in [16, 18] {
            let hdr =
                ColorConversion::new(VideoColor::new(9, transfer, 9, false), DefaultMatrix::Bt709);
            let (_, _, bytes) = source
                .render(ID, hdr, DisplayBounds::new(2, 2), &mut || false)
                .unwrap()
                .into_bgra();
            let renderer = hdr.renderer(10);
            for (pixel, luma) in bytes.as_chunks::<4>().0.iter().zip([64, 132, 640, 940]) {
                let (r, g, b) = renderer.rgb([luma, 550, 482]);
                assert_eq!(pixel, &[b, g, r, 255]);
            }
        }
    }

    #[test]
    fn p012_keeps_low_code_bits_and_skips_independent_row_padding() {
        let pack = |v: u16| ((v << 4) | 0x0f).to_le_bytes();
        let mut y = Vec::new();
        for row in [[257, 1431, 1533], [752, 1299, 3158], [2049, 2003, 3759]] {
            y.extend(row.into_iter().flat_map(pack));
            y.extend([0xff; 4]);
        }
        let mut uv = [2047, 2049, 2181, 1919]
            .into_iter()
            .flat_map(pack)
            .collect::<Vec<_>>();
        uv.extend([0xff; 6]);
        uv.extend([2001, 1941, 2161, 2079].into_iter().flat_map(pack));
        let source = BiPlanar420::new(PlaneFormat::P012Le, [3, 3], (&y, 10), (&uv, 14)).unwrap();
        for full in [false, true] {
            let color = ColorConversion::new(VideoColor::new(1, 1, 1, full), DefaultMatrix::Bt709);
            let (_, _, pixels) = source
                .render(ID, color, DisplayBounds::new(2, 2), &mut || false)
                .unwrap()
                .into_bgra();
            let values = [
                [257, 2047, 2049],
                [1533, 2181, 1919],
                [2049, 2001, 1941],
                [3759, 2161, 2079],
            ];
            let renderer = color.renderer(12);
            for (pixel, v) in pixels.as_chunks::<4>().0.iter().zip(values) {
                let (r, g, b) = renderer.rgb(v);
                assert_eq!(pixel, &[b, g, r, 255]);
            }
        }
        assert!(BiPlanar420::new(PlaneFormat::P012Le, [3, 3], (&y, 10), (&uv[..21], 14)).is_none());
    }

    #[test]
    fn surface_range_only_fills_an_unspecified_range() {
        let signal = VideoColor {
            full_range: None,
            ..VideoColor::new(1, 1, 1, false)
        };
        let conversion = ColorConversion::new(signal, DefaultMatrix::Bt709);
        for (full, level) in [(false, 0), (true, 16)] {
            let image = BiPlanar420::new(PlaneFormat::Nv12, [1, 1], (&[16], 1), (&[128, 128], 2))
                .unwrap()
                .with_range(Some(full))
                .render(ID, conversion, DisplayBounds::new(1, 1), &mut || false)
                .unwrap();
            assert_eq!(image.into_bgra().2, [level, level, level, 255]);
        }
        assert_eq!(conversion.effective().full_range, None);
    }

    #[test]
    fn checked_plane_extents_cover_partial_last_rows_and_cancelled_conversions() {
        let bytes = [128; 32];
        let invalid = |size, stride, y: &[u8], uv: &[u8]| {
            assert!(
                BiPlanar420::new(PlaneFormat::P010Le, size, (y, stride), (uv, stride)).is_none()
            );
        };
        invalid([0, 1], 4, &bytes, &bytes);
        invalid([3, 1], 6, &bytes, &bytes);
        invalid([3, 3], 8, &bytes[..21], &bytes);
        invalid([3, 3], 8, &bytes, &bytes[..15]);
        invalid([2, 4], usize::MAX, &bytes, &bytes);
        invalid([u32::MAX, u32::MAX], usize::MAX, &bytes, &bytes);
        let src = BiPlanar420::new(PlaneFormat::Nv12, [2, 4], (&bytes, 2), (&bytes, 2)).unwrap();
        let mut count = 0;
        assert!(
            src.render(ID, color(), DisplayBounds::new(2, 4), &mut || {
                count += 1;
                count > 1
            })
            .is_none()
        );
        let invalid = ColorConversion::new(VideoColor::new(9, 16, 10, false), DefaultMatrix::Bt709);
        assert!(
            src.render(ID, invalid, DisplayBounds::new(2, 4), &mut || false)
                .is_none()
        );
        assert!(
            src.with_range(Some(true))
                .render(ID, color(), DisplayBounds::new(2, 4), &mut || false)
                .is_none()
        );
        assert!(DisplayBounds::new(4096, 4096).fit(2560, 1440).is_none());
    }
}
