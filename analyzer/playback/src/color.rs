//! One interpretation for the visible RGB image, thumbnails and point probes.
//! Keep both declarations. A matrix used for display is not evidence that
//! the source signalled that matrix.
mod transfer;

use analyzer_core::VideoColor;

use crate::{PlaneLayout, YuvMatrix};

/// The transfer and gamut work following the YCbCr to RGB matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMapping {
    Matrix,
    Bt2020Pq,
    Bt2020Hlg,
    Bt2020Sdr,
    DisplayP3,
    /// Preserve the samples. Only a best-effort matrix preview is available.
    Approximate,
}

impl DisplayMapping {
    pub fn label(self) -> &'static str {
        match self {
            Self::Matrix => "RGB8",
            Self::Bt2020Pq => "BT.2100 PQ → sRGB",
            Self::Bt2020Hlg => "BT.2100 HLG → sRGB",
            Self::Bt2020Sdr => "BT.2020 → sRGB",
            Self::DisplayP3 => "Display P3 → sRGB",
            Self::Approximate => "RGB8 ≈",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultMatrix {
    Bt601,
    Bt709,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorConversion {
    coded: VideoColor,
    container: Option<VideoColor>,
    // No matrix can turn a mixture of colour and unrelated channels into RGB.
    default_matrix: Option<DefaultMatrix>,
}

impl ColorConversion {
    pub fn new(coded: VideoColor, default_matrix: DefaultMatrix) -> Self {
        Self {
            coded,
            default_matrix: Some(default_matrix),
            container: None,
        }
    }

    /// Preserve both signals for inspection without assuming a colour layout.
    pub fn components_only(coded: VideoColor) -> Self {
        Self {
            coded,
            container: None,
            default_matrix: None,
        }
    }

    pub fn with_container(mut self, container: Option<VideoColor>) -> Self {
        self.container = container;
        self
    }

    pub fn coded(self) -> VideoColor {
        self.coded
    }

    pub fn container(self) -> Option<VideoColor> {
        self.container
    }

    /// A new in-band sequence may supersede the original sample entry.
    /// Fill only missing or explicitly unspecified H.273 fields from it.
    pub fn effective(self) -> VideoColor {
        let a = self.coded;
        let b = self.container.unwrap_or_default();
        let code =
            |coded: Option<u16>, container| coded.filter(|&id| id != 2).or(container).or(coded);
        VideoColor {
            primaries: code(a.primaries, b.primaries),
            transfer: code(a.transfer, b.transfer),
            matrix: code(a.matrix, b.matrix),
            full_range: a.full_range.or(b.full_range),
        }
    }

    pub fn conflicting(self) -> bool {
        let Some(b) = self.container else {
            return false;
        };
        let a = self.coded;
        let differs = |x: Option<u16>, y: Option<u16>| {
            x.zip(y).is_some_and(|(x, y)| x != 2 && y != 2 && x != y)
        };
        differs(a.primaries, b.primaries)
            || differs(a.transfer, b.transfer)
            || differs(a.matrix, b.matrix)
            || a.full_range.zip(b.full_range).is_some_and(|(x, y)| x != y)
    }

    pub fn matrix(self) -> Option<YuvMatrix> {
        self.matrix_with_default_range(false)
    }

    /// The surface format may supply a range when neither input did.
    pub fn matrix_with_default_range(self, full: bool) -> Option<YuvMatrix> {
        let signal = self.effective();
        let default = match self.default_matrix? {
            DefaultMatrix::Bt601 => 6,
            DefaultMatrix::Bt709 => 1,
        };
        let code = signal
            .matrix
            .filter(|&id| id != 2)
            .and_then(|v| u8::try_from(v).ok())
            .unwrap_or(default);
        Some(YuvMatrix::from_cicp(
            code,
            signal.full_range.unwrap_or(full),
        ))
    }

    /// Mapping available without seeing decoded planes. A bounded frame
    /// can additionally identify studio-swing sRGB on physical GBR planes.
    pub fn mapping(self) -> Option<DisplayMapping> {
        self.default_matrix.map(|_| self.signal_mapping())
    }

    fn signal_mapping(self) -> DisplayMapping {
        let v = self.effective();
        // H.273 tables 2–4. In particular, BT.2020 constant luminance
        // and ICtCp cannot be expanded by the non-constant-luminance matrix.
        let known = match v.matrix {
            // A studio identity signal needs matching unsubsampled RGB
            // planes. Unbound conversions must not assume that layout.
            Some(0) if v.full_range != Some(true) => return DisplayMapping::Approximate,
            Some(0) => true,
            Some(1 | 5 | 6 | 7 | 9) => true,
            None | Some(2) => false,
            _ => return DisplayMapping::Approximate,
        };
        match (v.primaries, v.transfer) {
            (Some(9), Some(16)) if known => DisplayMapping::Bt2020Pq,
            (Some(9), Some(18)) if known => DisplayMapping::Bt2020Hlg,
            (Some(9), Some(1 | 6 | 14 | 15)) if known => DisplayMapping::Bt2020Sdr,
            (Some(12), Some(13)) if known => DisplayMapping::DisplayP3,
            (None | Some(1 | 2 | 5 | 6 | 7), None | Some(1 | 2 | 6 | 7 | 13 | 14 | 15)) => {
                DisplayMapping::Matrix
            }
            _ => DisplayMapping::Approximate,
        }
    }

    pub(crate) fn for_planes(
        self,
        layout: PlaneLayout,
        depth: u8,
        full: Option<bool>,
    ) -> Option<DisplayColor> {
        let matrix = self.matrix_with_default_range(full.unwrap_or(false))?;
        if matrix == YuvMatrix::IdentityLimited {
            // H.273 table 4 also permits YZX. Limit the new studio path to
            // explicitly signalled sRGB and three equal-depth full grids.
            if layout == PlaneLayout::Yuv444
                && (8..=16).contains(&depth)
                && self.effective() == VideoColor::new(1, 13, 0, false)
                && !self.conflicting()
            {
                return Some(DisplayColor {
                    matrix,
                    mapping: DisplayMapping::Matrix,
                    depth,
                });
            }
            return Some(DisplayColor {
                matrix: YuvMatrix::Bt601,
                mapping: DisplayMapping::Approximate,
                depth,
            });
        }
        Some(DisplayColor {
            matrix,
            mapping: self.signal_mapping(),
            depth,
        })
    }
}

pub(crate) struct DisplayColor {
    pub matrix: YuvMatrix,
    pub mapping: DisplayMapping,
    depth: u8,
}

impl DisplayColor {
    pub(crate) fn renderer(self) -> Renderer {
        let depth = self.depth;
        Renderer {
            matrix: self.matrix,
            transform: transfer::Transform::new(self.mapping, self.matrix, depth),
            depth,
        }
    }
}

pub(crate) struct Renderer {
    matrix: YuvMatrix,
    depth: u8,
    transform: Option<transfer::Transform>,
}

impl Renderer {
    #[inline]
    pub(crate) fn rgb(&self, samples: [u16; 3]) -> (u8, u8, u8) {
        match &self.transform {
            None => self.matrix.rgb_at_depth(samples, self.depth),
            Some(transform) => transform.rgb(samples),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color(cp: u16, tr: u16, mc: u16, full: bool) -> ColorConversion {
        ColorConversion::new(VideoColor::new(cp, tr, mc, full), DefaultMatrix::Bt709)
    }

    #[test]
    fn do_not_infer_hdr_from_resolution_bit_depth_or_a_matrix() {
        let unknown = ColorConversion::new(VideoColor::default(), DefaultMatrix::Bt709);
        assert_eq!(unknown.matrix().unwrap(), YuvMatrix::Bt709);
        assert_eq!(unknown.effective(), VideoColor::default());
        assert_eq!(unknown.mapping().unwrap(), DisplayMapping::Matrix);
        for signal in [
            color(9, 2, 9, false),
            color(9, 16, 2, false),
            color(9, 16, 10, false),
            color(9, 18, 14, false),
            color(9, 16, 0, false),
            color(12, 16, 1, false),
            color(9, 272, 9, false),
            color(9, 16, 265, false),
            color(265, 16, 9, false),
        ] {
            assert_eq!(
                signal.mapping().unwrap(),
                DisplayMapping::Approximate,
                "{signal:?}"
            );
        }
    }

    #[test]
    fn effective_fields_and_conflicts_survive_replacement_of_one_description() {
        let coded = color(9, 2, 9, false);
        let first = coded.with_container(Some(VideoColor::new(2, 16, 2, true)));
        assert!(first.conflicting());
        assert_eq!(first.effective(), VideoColor::new(9, 16, 9, false));
        assert_eq!(first.matrix().unwrap(), YuvMatrix::Bt2020);
        let next = first.with_container(Some(VideoColor::new(9, 18, 9, false)));
        assert!(!next.conflicting());
        assert_eq!(next.mapping().unwrap(), DisplayMapping::Bt2020Hlg);
        assert_eq!(first.mapping().unwrap(), DisplayMapping::Bt2020Pq);
        assert_eq!(next.with_container(None), coded);
    }

    #[test]
    fn studio_identity_requires_full_grids_and_an_unambiguous_srgb_signal() {
        let srgb = VideoColor::new(1, 13, 0, false);
        let studio = color(1, 13, 0, false);
        let from_container = ColorConversion::new(VideoColor::default(), DefaultMatrix::Bt709)
            .with_container(Some(srgb));
        for signal in [studio, from_container] {
            assert_eq!(signal.mapping().unwrap(), DisplayMapping::Approximate);
            for depth in [8, 10, 12, 16] {
                let plan = signal.for_planes(PlaneLayout::Yuv444, depth, None).unwrap();
                assert_eq!(plan.mapping, DisplayMapping::Matrix);
                assert_eq!(plan.matrix, YuvMatrix::IdentityLimited);
                assert!(!plan.matrix.full_range());
                let rgb = plan.renderer();
                let step = 1 << (depth - 8);
                assert_eq!(rgb.rgb([16 * step, 235 * step, 100 * step]), (98, 0, 255));
            }
            for layout in [
                PlaneLayout::Monochrome,
                PlaneLayout::Yuv420,
                PlaneLayout::Yuv422,
                PlaneLayout::Yuv440,
            ] {
                let plan = signal.for_planes(layout, 10, None).unwrap();
                assert_eq!(plan.mapping, DisplayMapping::Approximate);
                assert!(!plan.matrix.is_identity());
            }
        }
        for signal in [
            studio.with_container(Some(VideoColor::new(1, 13, 0, true))),
            ColorConversion::new(
                VideoColor {
                    full_range: None,
                    ..srgb
                },
                DefaultMatrix::Bt709,
            ),
            color(10, 17, 0, false), // YZX
            color(9, 16, 0, false),
        ] {
            let plan = signal.for_planes(PlaneLayout::Yuv444, 10, None).unwrap();
            assert_eq!(plan.mapping, DisplayMapping::Approximate);
            assert!(!plan.matrix.is_identity());
        }
    }

    #[test]
    fn normalize_full_range_and_identity_samples_before_transfer() {
        for depth in 8..=16 {
            let max = u16::MAX >> (16 - depth);
            let center = 1u16 << (depth - 1);
            let rgb = color(12, 13, 0, true)
                .for_planes(PlaneLayout::Yuv444, depth, None)
                .unwrap()
                .renderer();
            assert_eq!(rgb.rgb([0, 0, max]), (255, 0, 0));
            assert_eq!(rgb.rgb([max, 0, 0]), (0, 255, 0));
            assert_eq!(rgb.rgb([0, max, 0]), (0, 0, 255));
            for tr in [16, 18] {
                let full = color(9, tr, 9, true)
                    .for_planes(PlaneLayout::Yuv444, depth, None)
                    .unwrap()
                    .renderer();
                assert_eq!(full.rgb([0, center, center]), (0, 0, 0));
                assert_eq!(full.rgb([max, center, center]), (255, 255, 255));
                let limited = color(9, tr, 9, false)
                    .for_planes(PlaneLayout::Yuv444, depth, None)
                    .unwrap()
                    .renderer();
                let step = 1u16 << (depth - 8);
                assert_eq!(limited.rgb([16 * step, center, center]), (0, 0, 0));
                assert_eq!(limited.rgb([235 * step, center, center]), (255, 255, 255));
                let mut last = 0;
                for y in 0..=max {
                    let (r, g, b) = limited.rgb([y, center, center]);
                    assert!(
                        r >= last && r.abs_diff(g) <= 1 && r.abs_diff(b) <= 1,
                        "{depth} {tr} {y}"
                    );
                    last = r;
                }
            }
        }
    }
}
