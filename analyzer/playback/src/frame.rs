use std::{ops::Range, sync::Arc};

use crate::{model::BlockRect, reconstruction::Component};

mod planes;
use planes::Storage;
pub use planes::{AlphaSample, PlaneError, VideoPlanes};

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

/// Native component samples and, when defined, the RGB8 preview colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelSample {
    pub x: u32,
    pub y: u32,
    pub luma_y: u16,
    pub chroma_u: u16,
    pub chroma_v: u16,
    pub alpha: Option<AlphaSample>,
    /// Absent when the input describes components that cannot form a colour image.
    pub rgb: Option<[u8; 3]>,
}

/// 64-bin Y/U/V channel value distribution for histogram overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YuvHistogram {
    pub bin_width: u16,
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
    /// Studio-swing G, B, R with one common code range.
    IdentityLimited,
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
            (0, false) => Self::IdentityLimited,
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
            Self::Identity | Self::IdentityLimited => "GBR",
            Self::Bt601 | Self::Bt601Full => "BT.601",
            Self::Bt709 | Self::Bt709Full => "BT.709",
            Self::Bt2020 | Self::Bt2020Full => "BT.2020",
            Self::Smpte240 | Self::Smpte240Full => "SMPTE 240M",
        }
    }
    pub const fn is_identity(self) -> bool {
        matches!(self, Self::Identity | Self::IdentityLimited)
    }

    // H.273 (07/2024) §8.3, equations 23, 27–29 and 33–35. All three
    // identity components use the luma excursion, never the Cb/Cr one.
    pub(crate) fn code_range(self, depth: u8) -> (i32, i32) {
        let shift = depth - 8;
        if self.full_range() {
            (0, (1 << depth) - 1)
        } else {
            (16 << shift, 219 << shift)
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
    /// Rv, Gu, Gv, Bu scaled by 256 for the integer RGB8 conversion.
    /// Subtract the two green terms. Identity samples are already RGB.
    pub const fn chroma_coefficients(self) -> Option<[i32; 4]> {
        Some(match self {
            Self::Identity | Self::IdentityLimited => return None,
            Self::Bt601 => [409, 100, 208, 516],
            Self::Bt709 => [459, 55, 136, 541],
            Self::Bt2020 => [430, 48, 167, 548],
            Self::Smpte240 => [459, 66, 139, 532],
            Self::Bt601Full => [359, 88, 183, 454],
            Self::Bt709Full => [403, 48, 120, 475],
            Self::Bt2020Full => [377, 42, 146, 482],
            Self::Smpte240Full => [403, 58, 122, 467],
        })
    }

    /// Kr and Kb for expansion into nonlinear RGB before a transfer function.
    pub const fn luma_weights(self) -> Option<(f32, f32)> {
        Some(match self {
            Self::Identity | Self::IdentityLimited => return None,
            Self::Bt709 | Self::Bt709Full => (0.2126, 0.0722),
            Self::Bt601 | Self::Bt601Full => (0.299, 0.114),
            Self::Bt2020 | Self::Bt2020Full => (0.2627, 0.0593),
            Self::Smpte240 | Self::Smpte240Full => (0.212, 0.087),
        })
    }
    #[inline]
    pub fn rgb(self, y: u8, u: u8, v: u8) -> (u8, u8, u8) {
        self.rgb_at_depth([y.into(), u.into(), v.into()], 8)
    }

    /// The matrix operates on native code values. Quantize only once, at
    /// RGB8 output. Limited ranges scale by powers of two. Full range uses
    /// the entire code space, e.g. 0..1023 at ten bits.
    #[inline]
    pub(crate) fn rgb_at_depth(self, [y, u, v]: [u16; 3], depth: u8) -> (u8, u8, u8) {
        let shift = depth - 8;
        let max = (1i32 << depth) - 1;
        let Some([rv, gu, gv, bu]) = self.chroma_coefficients() else {
            // H.273 §8.3, equations 48–50. Clamp only the display copy.
            let (black, span) = self.code_range(depth);
            let to_byte = |sample| {
                let code = (i32::from(sample) - black).clamp(0, span);
                ((code * 255 + span / 2) / span) as u8
            };
            return (to_byte(v), to_byte(y), to_byte(u));
        };
        let c = if self.full_range() {
            256 * i32::from(y)
        } else {
            298 * (i32::from(y) - (16 << shift)).max(0)
        };
        let d = i32::from(u) - (128 << shift);
        let e = i32::from(v) - (128 << shift);
        let channel = |delta: i32| {
            let sum = c + delta;
            if shift > 0 && self.full_range() {
                let scale = i64::from(max) * 256;
                ((i64::from(sum) * 255 + scale / 2) / scale).clamp(0, 255) as u8
            } else {
                ((sum + (128 << shift)) >> depth).clamp(0, 255) as u8
            }
        };
        (channel(rv * e), channel(-gu * d - gv * e), channel(bu * d))
    }
}

/// Method declared by the encoded picture, independent of its container.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PictureHashMethod {
    Md5,
    Crc,
    Checksum,
}

impl PictureHashMethod {
    pub fn label(self) -> &'static str {
        match self {
            Self::Md5 => "MD5",
            Self::Crc => "CRC",
            Self::Checksum => "Checksum",
        }
    }
}

/// Verification is independent of picture availability. A monochrome picture
/// has no chroma checks, even when its display conversion synthesizes chroma.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PictureHashCheck {
    /// One digest covers the complete picture. It cannot identify a
    /// particular component when the verification fails.
    Frame {
        method: PictureHashMethod,
        matches: bool,
    },
    Compared {
        method: PictureHashMethod,
        y: bool,
        chroma: Option<[bool; 2]>,
    },
    Unsupported {
        hash_type: u8,
    },
    /// The declaration or its binding to this picture is invalid.
    Invalid(Box<crate::FrameError>),
    /// A suffix could not be fully examined. No invalid hash was established.
    Incomplete(Box<crate::FrameError>),
    /// The suffix exceeded the bounded scan before a verdict was possible.
    Limit(Box<crate::FrameError>),
}

impl PictureHashCheck {
    pub fn is_verified(&self) -> bool {
        matches!(
            self,
            Self::Frame { matches: true, .. }
                | Self::Compared {
                    y: true,
                    chroma: None | Some([true, true]),
                    ..
                }
        )
    }

    /// Only independently checked components have individual verdicts.
    pub fn components(&self) -> impl Iterator<Item = (Component, bool)> {
        let checks = match *self {
            Self::Compared {
                y,
                chroma: Some([cb, cr]),
                ..
            } => [Some(y), Some(cb), Some(cr)],
            Self::Compared {
                y, chroma: None, ..
            } => [Some(y), None, None],
            _ => [None; 3],
        };
        Component::ALL
            .into_iter()
            .zip(checks)
            .filter_map(|(name, check)| Some((name, check?)))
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
    /// On the native samples specified by the codec, before RGB conversion.
    /// AV2 declarations cover the visible crop and can include film grain.
    pub picture_hash: Option<PictureHashCheck>,
    pub planes: VideoPlanes,
    pub color: crate::ColorConversion,
    pub pts_ms: i64,
    pub label: String,
}

impl DecodedVideoFrame {
    pub fn width(&self) -> u32 {
        self.planes.width
    }

    pub fn height(&self) -> u32 {
        self.planes.height
    }

    pub fn layout(&self) -> PlaneLayout {
        self.planes.layout
    }

    fn display_color(&self) -> Option<crate::color::DisplayColor> {
        self.color
            .for_planes(self.layout(), self.source_bit_depth(), None)
    }

    pub fn matrix(&self) -> Option<YuvMatrix> {
        self.display_color().map(|d| d.matrix)
    }

    /// The mapping applied to these planes, including any layout restriction.
    pub fn mapping(&self) -> Option<crate::DisplayMapping> {
        self.display_color().map(|d| d.mapping)
    }

    pub fn source_bit_depth(&self) -> u8 {
        self.planes.bit_depth()
    }

    /// Adapt a remembered canvas choice to this picture. If the colour roles
    /// are unknown, show the first plane and label it as such. RGB exports
    /// and thumbnails still require an actual colour mapping.
    pub fn effective_channel(&self, channel: ChannelView) -> ChannelView {
        if channel == ChannelView::Rgb && self.matrix().is_none() {
            return ChannelView::LumaY;
        }
        self.layout_channel(channel)
    }

    fn layout_channel(&self, channel: ChannelView) -> ChannelView {
        match channel {
            ChannelView::ChromaU | ChannelView::ChromaV
                if self.layout() == PlaneLayout::Monochrome =>
            {
                ChannelView::LumaY
            }
            _ => channel,
        }
    }

    pub fn channel_label(&self, channel: ChannelView) -> &'static str {
        match self.effective_channel(channel) {
            ChannelView::Rgb => "RGB",
            ChannelView::LumaY => self.component_name(Component::Y),
            ChannelView::ChromaU => self.component_name(Component::Cb),
            ChannelView::ChromaV => self.component_name(Component::Cr),
        }
    }

    pub fn component_name(&self, component: Component) -> &'static str {
        match self.matrix() {
            None => ["P0", "P1", "P2"][component as usize],
            Some(m) if m.is_identity() => ["G", "B", "R"][component as usize],
            Some(_) => component.label(),
        }
    }

    /// Native plane address for a visible luma position.
    pub fn component_point(&self, component: Component, (x, y): (u32, u32)) -> Option<(u32, u32)> {
        if x >= self.width() || y >= self.height() {
            return None;
        }
        let (cx, cy) = self.layout().point(component, (x, y))?;
        let row = if component == Component::Y {
            cy
        } else {
            self.planes.chroma_row(x as usize, y as usize, cy as usize) as u32
        };
        Some((cx, row))
    }

    /// Return a visible luma position that selects this physical sample.
    pub fn visible_luma(
        &self,
        component: Component,
        crop: BlockRect,
        at: (u32, u32),
    ) -> Option<(u32, u32)> {
        if (crop.width, crop.height) != (self.width(), self.height()) {
            return None;
        }
        let (x, y) = self.layout().visible_luma(component, crop, at)?;
        Some((
            x,
            if component == Component::Y {
                y
            } else {
                self.planes.luma_row(x, y)
            },
        ))
    }

    /// A position on the tightly packed component plane, after cropping.
    pub fn component_sample(&self, component: Component, (x, y): (u32, u32)) -> Option<u16> {
        let (w, h) = self
            .layout()
            .dimensions(component, (self.width(), self.height()))?;
        if x >= w || y >= h {
            return None;
        }
        Some(
            self.planes
                .sample(component, y as usize * w as usize + x as usize),
        )
    }

    /// A missing component is distinct from a neutral sample.
    pub fn component_at(&self, component: Component, x: u32, y: u32) -> Option<u16> {
        self.component_sample(component, self.component_point(component, (x, y))?)
    }

    pub fn yuv_at(&self, x: u32, y: u32) -> Option<[u16; 3]> {
        let y0 = self.component_at(Component::Y, x, y)?;
        if self.layout() == PlaneLayout::Monochrome {
            let neutral = 1 << (self.source_bit_depth() - 1);
            return Some([y0, neutral, neutral]);
        }
        Some([
            y0,
            self.component_at(Component::Cb, x, y)?,
            self.component_at(Component::Cr, x, y)?,
        ])
    }

    pub fn probe_pixel(&self, x: u32, y: u32) -> Option<PixelSample> {
        let [luma_y, chroma_u, chroma_v] = self.yuv_at(x, y)?;
        let rgb = self.display_color().map(|display| {
            let (r, g, b) = display.renderer().rgb([luma_y, chroma_u, chroma_v]);
            [r, g, b]
        });
        Some(PixelSample {
            x,
            y,
            luma_y,
            chroma_u,
            chroma_v,
            alpha: self
                .planes
                .opacity(y as usize * self.width() as usize + x as usize),
            rgb,
        })
    }

    /// Tightly packed RGBA8. RGB needs a colour mapping. A native plane can
    /// still be viewed independently when its colour role is unknown.
    pub fn to_rgba(&self, channel: ChannelView) -> Option<Vec<u8>> {
        self.convert_packed::<false>(channel)
    }

    /// BGRA8 for GPUI with the same channel requirements as [`Self::to_rgba`].
    pub fn to_bgra(&self, channel: ChannelView) -> Option<Vec<u8>> {
        self.convert_packed::<true>(channel)
    }

    fn convert_packed<const BGRA: bool>(&self, channel: ChannelView) -> Option<Vec<u8>> {
        let channel = self.layout_channel(channel);
        match &self.planes.storage {
            Storage::Bytes(data) => self.render::<BGRA, _>(channel, data, 8),
            Storage::Wide { data, depth } => self.render::<BGRA, _>(channel, data, *depth),
        }
    }

    fn render<const BGRA: bool, T: Copy + Into<u16>>(
        &self,
        channel: ChannelView,
        [y, u, v]: &[Vec<T>; 3],
        depth: u8,
    ) -> Option<Vec<u8>> {
        let w = self.width() as usize;
        let h = self.height() as usize;
        let chroma = self.layout().sampling(Component::Cb);
        let (sx, sy) = chroma.unwrap_or_default();
        let uv_w = w.div_ceil(1 << sx);
        let alpha = (channel == ChannelView::Rgb)
            .then(|| self.planes.alpha())
            .flatten();
        let shift = depth - 8;
        let display = self.display_color();
        let gray = display.as_ref().is_none_or(|d| d.matrix.is_identity());
        let renderer = match channel {
            ChannelView::Rgb => Some(display?.renderer()),
            _ => None,
        };
        let mut out = vec![0; w * h * 4];
        for py in 0..h {
            let y_row = py * w;
            let uv_row = py >> sy;
            for px in 0..w {
                let i = y_row + px;
                let luma = y[i].into();
                let (cb, cr) = if chroma.is_some() {
                    let j = self.planes.chroma_row(px, py, uv_row) * uv_w + (px >> sx);
                    (u[j].into(), v[j].into())
                } else {
                    (128 << shift, 128 << shift)
                };
                let (r, g, b) = if let Some(renderer) = &renderer {
                    renderer.rgb([luma, cb, cr])
                } else if channel == ChannelView::LumaY {
                    let value = (luma >> shift) as u8;
                    (value, value, value)
                } else {
                    let value = ((if channel == ChannelView::ChromaU {
                        cb
                    } else {
                        cr
                    }) >> shift) as u8;
                    if gray {
                        (value, value, value)
                    } else {
                        let opposite = 128 - value / 2;
                        let g = 255 - value.abs_diff(128) / 2;
                        if channel == ChannelView::ChromaU {
                            (opposite, g, value)
                        } else {
                            (value, g, opposite)
                        }
                    }
                };
                let a = alpha.map_or(255, |(bit_depth, values)| {
                    AlphaSample {
                        bit_depth,
                        value: values[i],
                    }
                    .to_u8()
                });
                let pixel = if BGRA { [b, g, r, a] } else { [r, g, b, a] };
                out[i * 4..][..4].copy_from_slice(&pixel);
            }
        }
        Some(out)
    }

    pub fn yuv_histogram(&self) -> YuvHistogram {
        let shift = self.source_bit_depth() - 6;
        let [y_bins, u_bins, v_bins] = Component::ALL.map(|component| {
            let mut bins = [0; 64];
            for value in self.planes.samples(component) {
                bins[(value >> shift) as usize] += 1;
            }
            bins
        });
        YuvHistogram {
            bin_width: 1 << shift,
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
    fn a_whole_frame_hash_never_implies_a_component_verdict() {
        for matches in [true, false] {
            let check = PictureHashCheck::Frame {
                method: PictureHashMethod::Md5,
                matches,
            };
            assert_eq!(check.is_verified(), matches);
            assert_eq!(check.components().next(), None);
        }
        let mono = PictureHashCheck::Compared {
            method: PictureHashMethod::Md5,
            y: true,
            chroma: None,
        };
        assert!(mono.is_verified());
        assert_eq!(
            mono.components().collect::<Vec<_>>(),
            [(Component::Y, true)]
        );
    }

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

    fn color_signal(matrix: u16, full: bool) -> crate::ColorConversion {
        crate::ColorConversion::new(
            analyzer_core::VideoColor::new(2, 2, matrix, full),
            crate::DefaultMatrix::Bt709,
        )
    }

    fn picture(layout: PlaneLayout) -> DecodedVideoFrame {
        let (w, h) = layout.dimensions(Component::Cb, (5, 3)).unwrap_or_default();
        let n = (w * h) as u8;
        let values = [
            (80..95).collect::<Vec<u8>>(),
            (100..100 + n).collect(),
            (150..150 + n).collect(),
        ];
        DecodedVideoFrame {
            planes: VideoPlanes::try_from_rows(
                (5, 3),
                layout,
                8,
                |c| {
                    let (w, _) = layout.dimensions(c, (5, 3)).unwrap();
                    values[c as usize].chunks_exact(w as usize)
                },
                || false,
            )
            .unwrap(),
            pts_ms: 0,
            label: String::new(),
            color: color_signal(1, true),
            block_error: None,
            picture_hash: None,
            blocks: None,
        }
    }
    #[test]
    fn rendering_uses_low_bits_and_quantizes_once_for_probes_and_textures() {
        let mut mono = picture(PlaneLayout::Monochrome);
        mono.color = color_signal(1, false);
        let y = [64u16, 66, 940, 1023];
        mono.planes = VideoPlanes::try_from_rows(
            (4, 1),
            PlaneLayout::Monochrome,
            10,
            |c| {
                assert_eq!(c, Component::Y);
                std::iter::once(y.as_slice())
            },
            || false,
        )
        .unwrap();
        assert!(mono.planes.as_u8().is_none());
        assert_eq!(mono.planes.as_u16().unwrap()[0], y);
        assert_eq!(mono.component_at(Component::Cb, 1, 0), None);
        assert_eq!(mono.yuv_at(1, 0), Some([66, 512, 512]));
        let pixel = mono.probe_pixel(1, 0).unwrap();
        assert_eq!(pixel.rgb.unwrap(), [1; 3]);
        assert_eq!(
            mono.to_rgba(ChannelView::Rgb).unwrap(),
            [
                0, 0, 0, 255, 1, 1, 1, 255, 255, 255, 255, 255, 255, 255, 255, 255
            ]
        );
        let histogram = mono.yuv_histogram();
        assert_eq!(histogram.bin_width, 16);
        assert_eq!(histogram.y_bins[4], 2);
        assert_eq!(histogram.y_bins[63], 1);
        assert_eq!(histogram.v_bins, [0; 64]);

        let mut color = picture(PlaneLayout::Yuv444);
        let samples = [[2u16, 1023], [0, 512], [1023, 1]];
        color.planes = VideoPlanes::try_from_rows(
            (2, 1),
            PlaneLayout::Yuv444,
            10,
            |c| std::iter::once(samples[c as usize].as_slice()),
            || false,
        )
        .unwrap();
        color.color = color_signal(0, true);
        assert_eq!(
            color.to_bgra(ChannelView::Rgb).unwrap(),
            [0, 0, 255, 255, 128, 255, 0, 255]
        );
        assert_eq!(
            color.to_bgra(ChannelView::ChromaU).unwrap(),
            [0, 0, 0, 255, 128, 128, 128, 255]
        );
        for depth in 8..=16 {
            let max = u16::MAX >> (16 - depth);
            let center = 1u16 << (depth - 1);
            assert_eq!(
                YuvMatrix::Bt709Full.rgb_at_depth([max, center, center], depth),
                (255, 255, 255)
            );
            assert_eq!(
                YuvMatrix::Bt709Full.rgb_at_depth([0, center, center], depth),
                (0, 0, 0)
            );
            assert_eq!(
                YuvMatrix::Bt2020Full.rgb_at_depth([max, max, max], depth).0,
                255
            );
            assert_eq!(
                YuvMatrix::Bt709.rgb_at_depth([16 << (depth - 8), center, center], depth),
                (0, 0, 0)
            );
        }
    }

    #[test]
    fn plane_copy_checks_bounds_shape_precision_and_cancellation() {
        let copy = |w, h, depth, data: &[u16]| {
            VideoPlanes::try_from_rows(
                (w, h),
                PlaneLayout::Monochrome,
                depth,
                |_| data.chunks(2),
                || false,
            )
        };
        assert!(matches!(
            copy(0, 1, 10, &[]),
            Err(PlaneError::Dimensions(..))
        ));
        assert!(matches!(
            copy(u32::MAX, u32::MAX, 10, &[]),
            Err(PlaneError::Dimensions(..))
        ));
        for depth in [0, 7, 17, u8::MAX] {
            assert!(matches!(copy(1,1,depth,&[1]),Err(PlaneError::Depth(d)) if d==depth));
        }
        for samples in [&[][..], &[1][..], &[1, 2, 3, 4][..]] {
            assert!(matches!(
                copy(2, 1, 8, samples),
                Err(PlaneError::Shape(Component::Y))
            ));
        }
        assert!(copy(1, 1, 16, &[u16::MAX]).is_ok());
        for depth in 8..16 {
            assert!(matches!(
                copy(1, 1, depth, &[1 << depth]),
                Err(PlaneError::Range { .. })
            ));
        }
        let mut polls = 0;
        let stopped = VideoPlanes::try_from_rows(
            (1, 33),
            PlaneLayout::Monochrome,
            10,
            |_| std::iter::repeat_n(&[512u16][..], 33),
            || {
                polls += 1;
                polls == 2
            },
        );
        assert!(matches!(stopped, Err(PlaneError::Cancelled)));
        let odd = VideoPlanes::try_from_rows(
            (3, 3),
            PlaneLayout::Yuv420,
            8,
            |c| {
                if c == Component::Y {
                    [0u8; 9].chunks(3)
                } else {
                    [0u8; 3].chunks(2)
                }
            },
            || false,
        );
        assert!(matches!(odd, Err(PlaneError::Shape(Component::Cb))));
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
            let rgba = frame.to_rgba(ChannelView::Rgb).unwrap();
            let bgra = frame.to_bgra(ChannelView::Rgb).unwrap();
            for y in 0..3 {
                for x in 0..5 {
                    let pixel = frame.probe_pixel(x, y).unwrap();
                    let [r, g, b] = pixel.rgb.unwrap();
                    let i = (y * 5 + x) as usize * 4;
                    assert_eq!(rgba[i..i + 4], [r, g, b, 255]);
                    assert_eq!(bgra[i..i + 4], [b, g, r, 255]);
                }
            }
        }
    }
    #[test]
    fn component_inspection_does_not_invent_a_display_mapping() {
        let mut frame = picture(PlaneLayout::Yuv444);
        let coded = analyzer_core::VideoColor::new(1, 13, 0, true);
        let container = analyzer_core::VideoColor::new(9, 16, 9, false);
        frame.color =
            crate::ColorConversion::components_only(coded).with_container(Some(container));
        assert_eq!(frame.color.coded(), coded);
        assert_eq!(frame.color.container(), Some(container));
        assert!(frame.color.conflicting());
        assert!(frame.matrix().is_none());
        assert!(frame.mapping().is_none());
        assert!(frame.to_rgba(ChannelView::Rgb).is_none());
        assert_eq!(
            frame.effective_channel(ChannelView::Rgb),
            ChannelView::LumaY
        );
        assert_eq!(frame.channel_label(ChannelView::Rgb), "P0");
        assert_eq!(
            Component::ALL.map(|c| frame.component_name(c)),
            ["P0", "P1", "P2"]
        );
        assert!(frame.to_bgra(ChannelView::Rgb).is_none());
        let sample = frame.probe_pixel(0, 0).unwrap();
        assert_eq!(
            [sample.luma_y, sample.chroma_u, sample.chroma_v],
            [80, 100, 150]
        );
        assert_eq!(sample.rgb, None);
        for (channel, value) in [
            (ChannelView::LumaY, 80),
            (ChannelView::ChromaU, 100),
            (ChannelView::ChromaV, 150),
        ] {
            assert_eq!(
                &frame.to_rgba(channel).unwrap()[..4],
                &[value, value, value, 255]
            );
        }
    }

    #[test]
    fn a_remembered_chroma_channel_cannot_invent_a_monochrome_plane() {
        let frame = picture(PlaneLayout::Monochrome);
        for channel in [ChannelView::ChromaU, ChannelView::ChromaV] {
            assert_eq!(frame.effective_channel(channel), ChannelView::LumaY);
            assert_eq!(
                frame.to_bgra(channel).unwrap(),
                frame.to_bgra(ChannelView::LumaY).unwrap()
            );
        }
        let mut color = picture(PlaneLayout::Yuv444);
        color.color = color_signal(0, true);
        assert_eq!(
            Component::ALL.map(|c| color.component_name(c)),
            ["G", "B", "R"]
        );
    }

    #[test]
    fn studio_srgb_uses_the_native_gbr_range_before_quantizing() {
        let mut frame = picture(PlaneLayout::Yuv444);
        frame.color = crate::ColorConversion::new(
            analyzer_core::VideoColor::new(1, 13, 0, false),
            crate::DefaultMatrix::Bt709,
        );
        // Native samples from AVM 1.0.0 at (5,5), followed by nominal
        // black/white and headroom/footroom in a 10-bit signal.
        frame.planes = VideoPlanes::try_from_wide(
            (3, 1),
            PlaneLayout::Yuv444,
            10,
            [vec![159, 64, 940], vec![596, 940, 0], vec![415, 0, 1023]],
            || false,
        )
        .unwrap();
        let p = frame.probe_pixel(0, 0).unwrap();
        assert_eq!([p.luma_y, p.chroma_u, p.chroma_v], [159, 596, 415]);
        assert_eq!(p.rgb.unwrap(), [102, 28, 155]);
        assert_eq!(
            frame.to_rgba(ChannelView::Rgb).unwrap(),
            [102, 28, 155, 255, 0, 0, 255, 255, 255, 255, 0, 255]
        );
        assert_eq!(
            frame.to_bgra(ChannelView::Rgb).unwrap()[..4],
            [155, 28, 102, 255]
        );
        assert_eq!(
            frame.to_bgra(ChannelView::ChromaU).unwrap()[..4],
            [149, 149, 149, 255]
        );
        assert_eq!(
            Component::ALL.map(|c| frame.component_name(c)),
            ["G", "B", "R"]
        );
    }

    #[test]
    fn absent_chroma_and_identity_are_distinct_from_yuv() {
        let mono = picture(PlaneLayout::Monochrome);
        assert_eq!(mono.component_at(Component::Cb, 4, 2), None);
        assert_eq!(mono.yuv_histogram().u_bins, [0; 64]);
        assert_eq!(
            mono.to_rgba(ChannelView::Rgb).unwrap()[56..],
            [94, 94, 94, 255]
        );
        let mut gbr = picture(PlaneLayout::Yuv444);
        gbr.color = color_signal(0, true);
        assert!(gbr.matrix().unwrap().full_range());
        assert_eq!(
            gbr.to_rgba(ChannelView::Rgb).unwrap()[56..],
            [164, 94, 114, 255]
        );
        assert_eq!(
            gbr.to_bgra(ChannelView::Rgb).unwrap()[56..],
            [114, 94, 164, 255]
        );
    }
}
