use std::{ops::Range, sync::Arc};

use crate::{model::BlockRect, reconstruction::Component};

/// Native component sampling. Coordinates are luma-relative until the
/// visible crop has been mapped back to the coded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum PlaneLayout {
    Monochrome,
    Yuv420,
    Yuv422,
    Yuv440,
    Yuv444,
}

impl PlaneLayout {
    pub const fn from_subsampling(mono: bool, x: bool, y: bool) -> Self {
        match (mono, x, y) {
            (true, _, _) => Self::Monochrome,
            (_, true, true) => Self::Yuv420,
            (_, true, false) => Self::Yuv422,
            (_, false, true) => Self::Yuv440,
            (_, false, false) => Self::Yuv444,
        }
    }

    /// Horizontal and vertical log2 sample spacing in luma coordinates.
    pub const fn sampling(self, component: Component) -> Option<(u8, u8)> {
        if matches!(component, Component::Y) {
            return Some((0, 0));
        }
        match self {
            Self::Monochrome => None,
            Self::Yuv420 => Some((1, 1)),
            Self::Yuv422 => Some((1, 0)),
            Self::Yuv440 => Some((0, 1)),
            Self::Yuv444 => Some((0, 0)),
        }
    }

    pub fn point(self, component: Component, (x, y): (u32, u32)) -> Option<(u32, u32)> {
        let (sx, sy) = self.sampling(component)?;
        Some((x >> sx, y >> sy))
    }

    pub fn dimensions(self, component: Component, (w, h): (u32, u32)) -> Option<(u32, u32)> {
        let (sx, sy) = self.sampling(component)?;
        Some((w.div_ceil(1 << sx), h.div_ceil(1 << sy)))
    }

    /// Project both endpoints after applying the crop. Dividing the width
    /// alone loses a column when the first and last chroma cells are partial.
    pub fn window(self, component: Component, crop: BlockRect) -> Option<BlockRect> {
        let (x, y) = self.point(component, (crop.x, crop.y))?;
        let right = crop.x.checked_add(crop.width.checked_sub(1)?)?;
        let bottom = crop.y.checked_add(crop.height.checked_sub(1)?)?;
        let (last_x, last_y) = self.point(component, (right, bottom))?;
        Some(BlockRect {
            x,
            y,
            width: last_x - x + 1,
            height: last_y - y + 1,
        })
    }

    /// Return the first visible luma pixel covered by a coded component
    /// sample. Cropped-away samples and absent components are not clickable.
    pub fn visible_luma(
        self,
        component: Component,
        crop: BlockRect,
        at: (u32, u32),
    ) -> Option<(u32, u32)> {
        let (sx, sy) = self.sampling(component)?;
        let axis = |pos: u32, shift: u8, start: u32, size: u32| {
            let first = pos.checked_mul(1 << shift)?;
            let offset = first.saturating_sub(start);
            (pos >= start >> shift && offset < size).then_some(offset)
        };
        Some((
            axis(at.0, sx, crop.x, crop.width)?,
            axis(at.1, sy, crop.y, crop.height)?,
        ))
    }

    pub const fn components(self) -> &'static [Component] {
        match self {
            Self::Monochrome => &[Component::Y],
            _ => &Component::ALL,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Monochrome => "4:0:0",
            Self::Yuv420 => "4:2:0",
            Self::Yuv422 => "4:2:2",
            Self::Yuv440 => "4:4:0",
            Self::Yuv444 => "4:4:4",
        }
    }
}

/// Channel display mode for Zone 3 video inspection canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChannelView {
    #[default]
    Rgb,
    LumaY,
    ChromaU,
    ChromaV,
}

impl ChannelView {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rgb => "RGB",
            Self::LumaY => "Y (Luma)",
            Self::ChromaU => "U (Cb)",
            Self::ChromaV => "V (Cr)",
        }
    }
}

/// Exact pixel coordinates and YUV/RGB color components returned by pixel probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelSample {
    pub x: u32,
    pub y: u32,
    pub luma_y: u8,
    pub chroma_u: u8,
    pub chroma_v: u8,
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// 64-bin Y/U/V channel value distribution for histogram overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YuvHistogram {
    pub y_bins: [u32; 64],
    pub u_bins: [u32; 64],
    pub v_bins: [u32; 64],
}

/// Conversion applied uniformly to preview, probes and thumbnails.
/// Matrix coefficients without a declaration fall back to BT.601.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YuvMatrix {
    /// Full-range identity matrix. Physical planes are G, B, R.
    Identity,
    Bt601,
    Bt709,
    Bt2020,
    Smpte240,
    Bt601Full,
    Bt709Full,
    Bt2020Full,
    Smpte240Full,
}

impl YuvMatrix {
    pub fn from_cicp(matrix: u8, full: bool) -> Self {
        match (matrix, full) {
            (0, true) => Self::Identity,
            (1, false) => Self::Bt709,
            (1, true) => Self::Bt709Full,
            (9, false) => Self::Bt2020,
            (9, true) => Self::Bt2020Full,
            (7, false) => Self::Smpte240,
            (7, true) => Self::Smpte240Full,
            (_, true) => Self::Bt601Full,
            (_, false) => Self::Bt601,
        }
    }
    pub const fn label(self) -> &'static str {
        match self {
            Self::Identity => "GBR",
            Self::Bt601 | Self::Bt601Full => "BT.601",
            Self::Bt709 | Self::Bt709Full => "BT.709",
            Self::Bt2020 | Self::Bt2020Full => "BT.2020",
            Self::Smpte240 | Self::Smpte240Full => "SMPTE 240M",
        }
    }
    pub const fn full_range(self) -> bool {
        matches!(
            self,
            Self::Identity
                | Self::Bt601Full
                | Self::Bt709Full
                | Self::Bt2020Full
                | Self::Smpte240Full
        )
    }
    #[inline]
    pub fn rgb(self, y: u8, u: u8, v: u8) -> (u8, u8, u8) {
        let c = if self.full_range() {
            256 * y as i32
        } else {
            298 * (y as i32 - 16).max(0)
        };
        let d = u as i32 - 128;
        let e = v as i32 - 128;
        let (rv, gu, gv, bu) = match self {
            Self::Identity => return (v, y, u),
            Self::Bt601 => (409, 100, 208, 516),
            Self::Bt709 => (459, 55, 136, 541),
            Self::Bt2020 => (430, 48, 167, 548),
            Self::Smpte240 => (459, 66, 139, 532),
            Self::Bt601Full => (359, 88, 183, 454),
            Self::Bt709Full => (403, 48, 120, 475),
            Self::Bt2020Full => (377, 42, 146, 482),
            Self::Smpte240Full => (403, 58, 122, 467),
        };
        let channel = |delta: i32| ((c + delta + 128) >> 8).clamp(0, 255) as u8;
        (channel(rv * e), channel(-gu * d - gv * e), channel(bu * d))
    }
}

/// Tightly packed visible planes at the source sampling resolution. A
/// monochrome picture has empty U and V planes. Only display conversion
/// introduces neutral chroma.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    /// Captured with the selected picture only. Coordinates match the cropped preview.
    pub blocks: Option<crate::BlockMap>,
    /// A failed optional inspection does not invalidate a decoded preview.
    pub block_error: Option<crate::BlockError>,
    /// Precision before the conversion to 8-bit preview planes, including probes.
    pub source_bit_depth: u8,
    pub layout: PlaneLayout,
    pub matrix: YuvMatrix,
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub u_plane: Vec<u8>,
    pub v_plane: Vec<u8>,
    pub pts_ms: i64,
    pub label: String,
}

impl DecodedVideoFrame {
    /// A remembered chroma-only view can outlive a format change.
    pub fn effective_channel(&self, channel: ChannelView) -> ChannelView {
        match channel {
            ChannelView::ChromaU | ChannelView::ChromaV
                if self.layout == PlaneLayout::Monochrome =>
            {
                ChannelView::LumaY
            }
            _ => channel,
        }
    }

    pub fn component_name(&self, component: Component) -> &'static str {
        match (self.matrix, component) {
            (YuvMatrix::Identity, Component::Y) => "G",
            (YuvMatrix::Identity, Component::Cb) => "B",
            (YuvMatrix::Identity, Component::Cr) => "R",
            (_, Component::Y) => "Y",
            (_, Component::Cb) => "Cb",
            (_, Component::Cr) => "Cr",
        }
    }

    /// A missing component is distinct from a neutral sample.
    pub fn component_at(&self, component: Component, x: u32, y: u32) -> Option<u8> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let (cx, cy) = self.layout.point(component, (x, y))?;
        let (stride, _) = self
            .layout
            .dimensions(component, (self.width, self.height))?;
        let plane = match component {
            Component::Y => &self.y_plane,
            Component::Cb => &self.u_plane,
            Component::Cr => &self.v_plane,
        };
        plane
            .get(
                (cy as usize)
                    .checked_mul(stride as usize)?
                    .checked_add(cx as usize)?,
            )
            .copied()
    }

    pub fn yuv_at(&self, x: u32, y: u32) -> Option<[u8; 3]> {
        let y0 = self.component_at(Component::Y, x, y)?;
        if self.layout == PlaneLayout::Monochrome {
            return Some([y0, 128, 128]);
        }
        Some([
            y0,
            self.component_at(Component::Cb, x, y)?,
            self.component_at(Component::Cr, x, y)?,
        ])
    }

    pub fn probe_pixel(&self, x: u32, y: u32) -> Option<PixelSample> {
        let [luma_y, chroma_u, chroma_v] = self.yuv_at(x, y)?;
        let (r, g, b) = self.matrix.rgb(luma_y, chroma_u, chroma_v);
        Some(PixelSample {
            x,
            y,
            luma_y,
            chroma_u,
            chroma_v,
            r,
            g,
            b,
        })
    }

    /// Convert to tightly-packed RGBA8 bytes (length `width * height * 4`).
    pub fn to_rgba(&self, channel: ChannelView) -> Vec<u8> {
        self.convert_packed::<false>(channel)
    }

    /// Convert to tightly-packed BGRA8 bytes (`[b, g, r, a]`, matching `gpui::RenderImage`).
    pub fn to_bgra(&self, channel: ChannelView) -> Vec<u8> {
        self.convert_packed::<true>(channel)
    }

    fn convert_packed<const BGRA: bool>(&self, channel: ChannelView) -> Vec<u8> {
        let channel = self.effective_channel(channel);
        let w = self.width as usize;
        let h = self.height as usize;
        let (sx, sy) = self.layout.sampling(Component::Cb).unwrap_or((0, 0));
        let uv_w = w.div_ceil(1 << sx);
        let mut out = vec![0u8; w * h * 4];

        for py in 0..h {
            let y_row = py * w;
            let uv_row = (py >> sy) * uv_w;
            for px in 0..w {
                let y_idx = y_row + px;
                let uv_idx = uv_row + (px >> sx);
                let luma = self.y_plane.get(y_idx).copied().unwrap_or(16);
                let cb = self.u_plane.get(uv_idx).copied().unwrap_or(128);
                let cr = self.v_plane.get(uv_idx).copied().unwrap_or(128);

                let (r, g, b) = match channel {
                    ChannelView::Rgb => self.matrix.rgb(luma, cb, cr),
                    ChannelView::LumaY => (luma, luma, luma),
                    ChannelView::ChromaU if self.matrix == YuvMatrix::Identity => (cb, cb, cb),
                    ChannelView::ChromaV if self.matrix == YuvMatrix::Identity => (cr, cr, cr),
                    ChannelView::ChromaU => (
                        128u8.saturating_sub(cb / 2),
                        255u8.saturating_sub((cb as i16 - 128).unsigned_abs() as u8 / 2),
                        cb,
                    ),
                    ChannelView::ChromaV => (
                        cr,
                        255u8.saturating_sub((cr as i16 - 128).unsigned_abs() as u8 / 2),
                        128u8.saturating_sub(cr / 2),
                    ),
                };

                let dst = y_idx * 4;
                if BGRA {
                    out[dst] = b;
                    out[dst + 1] = g;
                    out[dst + 2] = r;
                    out[dst + 3] = 255;
                } else {
                    out[dst] = r;
                    out[dst + 1] = g;
                    out[dst + 2] = b;
                    out[dst + 3] = 255;
                }
            }
        }
        out
    }

    pub fn yuv_histogram(&self) -> YuvHistogram {
        let mut y_bins = [0u32; 64];
        let mut u_bins = [0u32; 64];
        let mut v_bins = [0u32; 64];

        for &v in &self.y_plane {
            y_bins[(v >> 2) as usize] += 1;
        }
        for &v in &self.u_plane {
            u_bins[(v >> 2) as usize] += 1;
        }
        for &v in &self.v_plane {
            v_bins[(v >> 2) as usize] += 1;
        }
        YuvHistogram {
            y_bins,
            u_bins,
            v_bins,
        }
    }
}

/// ITU-R BT.709 limited-range `[16..235]` / `[16..240]` YCbCr -> RGB8 conversion.
#[inline]
pub fn yuv_bt709_to_rgb(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    YuvMatrix::Bt709.rgb(y, u, v)
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecodedAudioChunk {
    pub sample_rate: u32,
    pub layout: crate::ChannelLayout,
    pub probe: Option<Arc<crate::AudioProbe>>,
    /// Missing samples shared by all channels, in per-channel sample indices.
    /// These half-open ranges are ordered, nonempty, disjoint and in bounds.
    /// Empty for complete audio. Zeros here preserve timing for playback only.
    pub gaps: Vec<Range<usize>>,
    /// Interleaved PCM, with 1.0 representing full scale.
    pub samples: Vec<f32>,
}

/// Measurements and addressable samples for one decoded access unit.
/// Windowed playback and the stream overview have independent budgets.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioAnalysis {
    pub sample_rate: u32,
    pub layout: crate::ChannelLayout,
    pub probe: Option<Arc<crate::AudioProbe>>,
    pub samples_per_channel: usize,
    pub channels: Vec<ChannelAnalysis>,
    /// Same sample clock and gap semantics as the source PCM.
    pub gaps: Arc<[Range<usize>]>,
    /// The spectrum uses a single uninterrupted run, never playback padding.
    pub spectrum_samples: Range<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChannelAnalysis {
    /// Absolute sample peak and RMS, both linear relative to full scale.
    pub peak: f32,
    pub rms: f32,
    /// Signed PCM in channel order, including playback spacing. Use
    /// `AudioAnalysis::sample` to read a measured value.
    pub samples: Arc<[f32]>,
    pub spectrum: crate::Spectrum,
}

/// Intersect a per-channel sample range with all available PCM. Callers
/// keep the original sample clock even when one frame has several runs.
pub fn measured_ranges(
    gaps: &[Range<usize>],
    mut range: Range<usize>,
) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut gaps = gaps[gaps.partition_point(|gap| gap.end <= range.start)..].iter();
    std::iter::from_fn(move || {
        while !range.is_empty() {
            let start = range.start;
            let Some(gap) = gaps.next() else {
                range.start = range.end;
                return Some(start..range.end);
            };
            range.start = start.max(gap.end);
            if gap.start > start {
                return Some(start..gap.start.min(range.end));
            }
        }
        None
    })
}

impl AudioAnalysis {
    /// A real zero is silence. Missing PCM has no sample value.
    pub fn sample(&self, channel: usize, index: usize) -> Option<f32> {
        let value = self.channels.get(channel)?.samples.get(index)?;
        measured_ranges(&self.gaps, index..index + 1)
            .next()
            .map(|_| *value)
    }
}

impl DecodedAudioChunk {
    pub fn valid_gaps(&self) -> bool {
        let frames = self
            .samples
            .len()
            .checked_div(self.layout.len())
            .unwrap_or(0);
        let mut end = 0;
        self.gaps.iter().all(|gap| {
            let valid = end <= gap.start && !gap.is_empty() && gap.end <= frames;
            end = gap.end;
            valid
        })
    }

    pub(crate) fn spectrum_samples(&self) -> Range<usize> {
        let frames = self
            .samples
            .len()
            .checked_div(self.layout.len())
            .unwrap_or(0);
        let run = measured_ranges(&self.gaps, 0..frames)
            .max_by_key(|r| (r.len(), std::cmp::Reverse(r.start)))
            .unwrap_or_default();
        run.start..run.start + run.len().min(crate::spectrum::MAX_WINDOW)
    }

    pub fn analysis(&self) -> AudioAnalysis {
        let stride = self.layout.len();
        let frames = self.samples.len().checked_div(stride).unwrap_or(0);
        let spectrum_samples = self.spectrum_samples();
        let mut fft = crate::spectrum::SpectrumAnalyzer::new(spectrum_samples.len());
        let channels = (0..stride)
            .map(|channel| {
                let mut peak = 0.0_f32;
                let mut power = 0.0_f64;
                let mut samples = vec![0.; frames];
                let mut measured = 0;
                for run in measured_ranges(&self.gaps, 0..frames) {
                    measured += run.len();
                    for n in run {
                        let sample = self.samples[n * stride + channel];
                        peak = peak.max(sample.abs());
                        power += f64::from(sample).powi(2);
                        samples[n] = sample;
                    }
                }
                let rms = (power / measured.max(1) as f64).sqrt() as f32;
                ChannelAnalysis {
                    peak,
                    rms,
                    samples: samples.into(),
                    spectrum: fft.measure(self, channel),
                }
            })
            .collect();
        AudioAnalysis {
            sample_rate: self.sample_rate,
            layout: self.layout.clone(),
            probe: self.probe.clone(),
            samples_per_channel: frames,
            gaps: self.gaps.as_slice().into(),
            spectrum_samples,
            channels,
        }
    }

    /// A bucket with no measurements is distinct from measured silence.
    pub fn peak_envelope(&self, buckets: usize) -> Vec<Option<f32>> {
        let stride = self.layout.len();
        let frames = self.samples.len().checked_div(stride).unwrap_or(0);
        (0..buckets)
            .map(|i| {
                let start = i * frames / buckets;
                let end = (i + 1) * frames / buckets;
                measured_ranges(&self.gaps, start..end)
                    .flat_map(|r| &self.samples[r.start * stride..r.end * stride])
                    .map(|s| s.abs())
                    .reduce(f32::max)
            })
            .collect()
    }
}

#[cfg(test)]
mod plane_tests {
    use super::*;

    #[test]
    fn cropped_plane_windows_and_reverse_navigation_agree_on_both_axes() {
        let crop = BlockRect {
            x: 3,
            y: 5,
            width: 4,
            height: 6,
        };
        for layout in [
            PlaneLayout::Yuv420,
            PlaneLayout::Yuv422,
            PlaneLayout::Yuv440,
            PlaneLayout::Yuv444,
            PlaneLayout::Monochrome,
        ] {
            for component in Component::ALL {
                let Some(window) = layout.window(component, crop) else {
                    assert_eq!(layout, PlaneLayout::Monochrome);
                    assert_ne!(component, Component::Y);
                    assert!(layout.visible_luma(component, crop, (3, 5)).is_none());
                    continue;
                };
                for y in 0..12 {
                    for x in 0..10 {
                        let point = layout.visible_luma(component, crop, (x, y));
                        assert_eq!(
                            point.is_some(),
                            (window.x..window.x + window.width).contains(&x)
                                && (window.y..window.y + window.height).contains(&y)
                        );
                        if let Some((u, v)) = point {
                            assert_eq!(
                                layout.point(component, (u + crop.x, v + crop.y)),
                                Some((x, y))
                            );
                        }
                    }
                }
            }
        }
        let cb = Component::Cb;
        let window = PlaneLayout::Yuv422.window(cb, crop).unwrap();
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (1, 5, 3, 6)
        );
        assert_eq!(
            PlaneLayout::Yuv420.visible_luma(cb, crop, (1, 2)),
            Some((0, 0))
        );
        assert_eq!(
            PlaneLayout::Yuv420.visible_luma(cb, crop, (u32::MAX, 2)),
            None
        );
        assert_eq!(
            PlaneLayout::Yuv420.window(cb, BlockRect { width: 0, ..crop }),
            None
        );
        assert_eq!(
            PlaneLayout::Yuv440.window(
                cb,
                BlockRect {
                    x: u32::MAX,
                    ..crop
                }
            ),
            None
        );
    }

    fn picture(layout: PlaneLayout) -> DecodedVideoFrame {
        let (w, h) = layout.dimensions(Component::Cb, (5, 3)).unwrap_or_default();
        let n = (w * h) as u8;
        DecodedVideoFrame {
            width: 5,
            height: 3,
            layout,
            source_bit_depth: 8,
            pts_ms: 0,
            label: String::new(),
            matrix: YuvMatrix::Bt709Full,
            block_error: None,
            blocks: None,
            y_plane: (80..95).collect(),
            u_plane: (100..100 + n).collect(),
            v_plane: (150..150 + n).collect(),
        }
    }
    #[test]
    fn odd_extents_and_each_subsampling_axis_match_the_uploaded_pixels() {
        for (layout, expected) in [
            (PlaneLayout::Yuv420, 5),
            (PlaneLayout::Yuv422, 8),
            (PlaneLayout::Yuv440, 9),
            (PlaneLayout::Yuv444, 14),
        ] {
            let frame = picture(layout);
            assert_eq!(
                frame.yuv_at(4, 2),
                Some([94, 100 + expected, 150 + expected])
            );
            assert_eq!(frame.yuv_at(5, 2), None);
            let rgba = frame.to_rgba(ChannelView::Rgb);
            let bgra = frame.to_bgra(ChannelView::Rgb);
            for y in 0..3 {
                for x in 0..5 {
                    let pixel = frame.probe_pixel(x, y).unwrap();
                    let i = (y * 5 + x) as usize * 4;
                    assert_eq!(rgba[i..i + 4], [pixel.r, pixel.g, pixel.b, 255]);
                    assert_eq!(bgra[i..i + 4], [pixel.b, pixel.g, pixel.r, 255]);
                }
            }
        }
    }
    #[test]
    fn a_remembered_chroma_channel_cannot_invent_a_monochrome_plane() {
        let frame = picture(PlaneLayout::Monochrome);
        for channel in [ChannelView::ChromaU, ChannelView::ChromaV] {
            assert_eq!(frame.effective_channel(channel), ChannelView::LumaY);
            assert_eq!(frame.to_bgra(channel), frame.to_bgra(ChannelView::LumaY));
        }
        let mut color = picture(PlaneLayout::Yuv444);
        color.matrix = YuvMatrix::Identity;
        assert_eq!(
            Component::ALL.map(|c| color.component_name(c)),
            ["G", "B", "R"]
        );
    }

    #[test]
    fn absent_chroma_and_identity_are_distinct_from_yuv() {
        let mono = picture(PlaneLayout::Monochrome);
        assert_eq!(mono.component_at(Component::Cb, 4, 2), None);
        assert_eq!(mono.yuv_histogram().u_bins, [0; 64]);
        assert_eq!(mono.to_rgba(ChannelView::Rgb)[56..], [94, 94, 94, 255]);
        let mut gbr = picture(PlaneLayout::Yuv444);
        gbr.matrix = YuvMatrix::from_cicp(0, true);
        assert!(gbr.matrix.full_range());
        assert_eq!(gbr.to_rgba(ChannelView::Rgb)[56..], [164, 94, 114, 255]);
        assert_eq!(gbr.to_bgra(ChannelView::Rgb)[56..], [114, 94, 164, 255]);
    }
}
