//! Negotiate the decoded component planes and validate their geometry.
//! No base-address lock or CPU access to the decoder's storage is needed.
use objc2_core_foundation::{CFArray, CFNumber, CFRetained};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane,
};
use objc2_metal::MTLPixelFormat;

use analyzer_playback::{ColorConversion, DisplayMapping, display::DisplayBounds};

use analyzer_display_source::{RequiredOutput, valid_size};

use super::Failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Format {
    code: u32,
    depth: u32,
    full: bool,
    shift: [u32; 2],
}

impl Format {
    pub const F444: Self = Self::new(b"444f", 8, true, [0, 0]);
    pub const X422: Self = Self::new(b"x422", 10, false, [1, 0]);
    pub const SV44: Self = Self::new(b"sv44", 16, false, [0, 0]);
    pub const S4AS: Self = Self::new(b"s4as", 16, false, [0, 0]);

    const fn new(code: &[u8; 4], depth: u32, full: bool, shift: [u32; 2]) -> Self {
        Self {
            code: u32::from_be_bytes(*code),
            depth,
            full,
            shift,
        }
    }
}

// Offer every representation we can actually map, so VideoToolbox can
// choose the bit depth, range and subsampling native to the stream.
const FORMATS: [Format; 12] = [
    Format::new(b"420v", 8, false, [1, 1]),
    Format::new(b"420f", 8, true, [1, 1]),
    Format::new(b"x420", 10, false, [1, 1]),
    Format::new(b"xf20", 10, true, [1, 1]),
    Format::X422,
    Format::new(b"xf22", 10, true, [1, 0]),
    Format::new(b"422v", 8, false, [1, 0]),
    Format::new(b"422f", 8, true, [1, 0]),
    Format::new(b"x444", 10, false, [0, 0]),
    Format::new(b"xf44", 10, true, [0, 0]),
    Format::new(b"444v", 8, false, [0, 0]),
    Format::F444,
];

/// Some codecs require a particular depth or a separate alpha plane.
/// Negotiate and verify the same contract for every output image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Output(RequiredOutput);

impl From<RequiredOutput> for Output {
    fn from(output: RequiredOutput) -> Self {
        Self(output)
    }
}

impl Output {
    fn exact(self) -> Option<(Format, [u16; 2])> {
        Some(match self.0 {
            RequiredOutput::Native => return None,
            RequiredOutput::Gbr8(size) => (Format::F444, size),
            RequiredOutput::Yuv422(size) => (Format::X422, size),
            RequiredOutput::Yuv444(size) => (Format::SV44, size),
            RequiredOutput::Yuva444(size) => (Format::S4AS, size),
        })
    }

    pub fn formats(self) -> CFRetained<CFArray<CFNumber>> {
        let number = |format: Format| CFNumber::new_i32(format.code as i32);
        match self.exact() {
            None => CFArray::from_retained_objects(&FORMATS.map(number)),
            Some((format, _)) => CFArray::from_retained_objects(&[number(format)]),
        }
    }

    pub fn accepts_size(self, width: i32, height: i32) -> bool {
        self.exact()
            .is_none_or(|(_, size)| size.map(i32::from) == [width, height])
    }

    fn resolve(self, code: u32) -> Result<Format, Failure> {
        match self.exact() {
            None => FORMATS.into_iter().find(|f| f.code == code),
            Some((format, _)) => (format.code == code).then_some(format),
        }
        .ok_or(Failure::PixelFormat)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Plane {
    pub width: usize,
    pub height: usize,
    pub format: MTLPixelFormat,
}

/// Layout of the texture components, mirrored by the preview kernel.
#[repr(u32)]
enum Components {
    Yuv = 0,
    Yuva = 1,
    Gbr = 2,
}

/// Four 16-byte vectors, in the order used by the preview kernel.
#[repr(C, align(16))]
pub(super) struct Program {
    pub output: [u32; 4],
    input: [u32; 4],
    chroma: [i32; 4],
    luma: [f32; 4],
}
const _: () = assert!(size_of::<Program>() == 64);

pub(super) struct Surface {
    pub planes: [Plane; 2],
    pub alpha: Option<Plane>,
    pub program: Program,
}

impl Surface {
    pub fn new(
        buffer: &CVPixelBuffer,
        output: Output,
        color: ColorConversion,
        bounds: DisplayBounds,
    ) -> Result<Self, Failure> {
        let code = CVPixelBufferGetPixelFormatType(buffer);
        let width = CVPixelBufferGetWidth(buffer);
        let height = CVPixelBufferGetHeight(buffer);
        let count = CVPixelBufferGetPlaneCount(buffer);
        let mut planes = [(0, 0); 3];
        let planes = planes.get_mut(..count).ok_or(Failure::PixelFormat)?;
        for (i, plane) in planes.iter_mut().enumerate() {
            *plane = (
                CVPixelBufferGetWidthOfPlane(buffer, i),
                CVPixelBufferGetHeightOfPlane(buffer, i),
            );
        }
        Self::checked(output, code, (width, height), planes, color, bounds)
    }

    fn checked(
        output: Output,
        code: u32,
        (width, height): (usize, usize),
        planes: &[(usize, usize)],
        color: ColorConversion,
        bounds: DisplayBounds,
    ) -> Result<Self, Failure> {
        let f = output.resolve(code)?;
        let alpha = f == Format::S4AS;
        if planes.len() != 2 + usize::from(alpha) {
            return Err(Failure::PixelFormat);
        }
        if width > 8192
            || height > 8192
            || !valid_size(width as i32, height as i32)
            || !output.accepts_size(width as i32, height as i32)
        {
            return Err(Failure::Dimensions);
        }
        let [sx, sy] = f.shift;
        let chroma = (width.div_ceil(1 << sx), height.div_ceil(1 << sy));
        if planes[..2] != [(width, height), chroma] || (alpha && planes[2] != (width, height)) {
            return Err(Failure::Dimensions);
        }
        let (w, h) = bounds
            .fit(width as u32, height as u32)
            .ok_or(Failure::Dimensions)?;
        let mapping = match color.mapping() {
            DisplayMapping::Matrix => 0,
            DisplayMapping::Bt2020Pq => 1,
            DisplayMapping::Bt2020Hlg => 2,
            DisplayMapping::Bt2020Sdr => 3,
            DisplayMapping::DisplayP3 => 4,
            DisplayMapping::Approximate => return Err(Failure::Color),
        };
        let matrix = color.matrix_with_default_range(f.full);
        if color
            .effective()
            .full_range
            .is_some_and(|range| range != f.full)
        {
            // A range change can modify the codes, e.g. after a system
            // conversion. Do not silently apply the old range to this image.
            return Err(Failure::Color);
        }
        let [y, uv] = if f.depth == 8 {
            [MTLPixelFormat::R8Unorm, MTLPixelFormat::RG8Unorm]
        } else {
            [MTLPixelFormat::R16Unorm, MTLPixelFormat::RG16Unorm]
        };
        if !output.0.accepts_color(color) {
            return Err(Failure::Color);
        }
        let (components, chroma_coefficients, luma) = match output.0 {
            RequiredOutput::Gbr8(_) => (Components::Gbr, [0; 4], [0.; 4]),
            _ => {
                let (kr, kb) = matrix.luma_weights().ok_or(Failure::Color)?;
                let coefficients = matrix.chroma_coefficients().ok_or(Failure::Color)?;
                let components = if alpha {
                    Components::Yuva
                } else {
                    Components::Yuv
                };
                (components, coefficients, [kr, kb, 0., 0.])
            }
        };
        Ok(Self {
            planes: [
                Plane {
                    width,
                    height,
                    format: y,
                },
                Plane {
                    width: chroma.0,
                    height: chroma.1,
                    format: uv,
                },
            ],
            alpha: alpha.then_some(Plane {
                width,
                height,
                format: MTLPixelFormat::R16Unorm,
            }),
            program: Program {
                output: [w, h, f.depth, mapping],
                input: [sx, sy, u32::from(f.full), components as u32],
                chroma: chroma_coefficients,
                luma,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::VideoColor;
    use analyzer_playback::DefaultMatrix;

    fn program(code: &[u8; 4], uv: (usize, usize), color: VideoColor) -> Result<Program, Failure> {
        Surface::checked(
            Output(RequiredOutput::Native),
            u32::from_be_bytes(*code),
            (65, 49),
            &[(65, 49), uv],
            ColorConversion::new(color, DefaultMatrix::Bt709),
            DisplayBounds::new(24, 24),
        )
        .map(|s| s.program)
    }

    #[test]
    fn native_layout_and_visible_extent_determine_sampling() {
        for fmt in FORMATS {
            let [sx, sy] = fmt.shift;
            let uv = (65usize.div_ceil(1 << sx), 49usize.div_ceil(1 << sy));
            let color = VideoColor::new(9, 16, 9, fmt.full);
            let p = program(&fmt.code.to_be_bytes(), uv, color).unwrap();
            assert_eq!(p.output, [24, 18, fmt.depth, 1]);
            assert_eq!(p.input, [sx, sy, u32::from(fmt.full), 0]);
            assert!(matches!(
                program(&fmt.code.to_be_bytes(), (uv.0 - 1, uv.1), color),
                Err(Failure::Dimensions)
            ));
        }
        let full = program(b"420f", (33, 25), VideoColor::default()).unwrap();
        assert_eq!(full.chroma, [403, 48, 120, 475]);
        assert_eq!(full.input[2], 1);
    }

    #[test]
    fn exact_output_requires_the_promised_depth_geometry_and_opacity() {
        let check = |required, actual: Format, planes: &[(usize, usize)]| {
            Surface::checked(
                Output(required),
                actual.code,
                (65, 49),
                planes,
                ColorConversion::new(VideoColor::default(), DefaultMatrix::Bt709),
                DisplayBounds::new(24, 24),
            )
        };
        let planes = [(65, 49); 3];
        let alpha = check(RequiredOutput::Yuva444([65, 49]), Format::S4AS, &planes).unwrap();
        assert_eq!(alpha.program.input, [0, 0, 0, 1]);
        assert_eq!(alpha.program.output[2], 16);
        assert_eq!(alpha.alpha.unwrap().format, MTLPixelFormat::R16Unorm);
        let opaque = check(RequiredOutput::Yuv444([65, 49]), Format::SV44, &planes[..2]).unwrap();
        assert!(opaque.alpha.is_none());
        assert!(matches!(
            check(
                RequiredOutput::Yuva444([65, 49]),
                Format::SV44,
                &planes[..2]
            ),
            Err(Failure::PixelFormat)
        ));
        assert!(matches!(
            check(
                RequiredOutput::Yuva444([65, 49]),
                Format::S4AS,
                &planes[..2]
            ),
            Err(Failure::PixelFormat)
        ));
        assert!(matches!(
            check(
                RequiredOutput::Yuva444([65, 49]),
                Format::S4AS,
                &[(65, 49), (65, 49), (64, 49)]
            ),
            Err(Failure::Dimensions)
        ));
        assert!(matches!(
            Output(RequiredOutput::Native).resolve(Format::S4AS.code),
            Err(Failure::PixelFormat)
        ));
    }

    #[test]
    fn identity_cannot_be_inferred_from_a_surface_or_a_matrix_alone() {
        let full = VideoColor::new(1, 13, 0, true);
        let yuv = VideoColor::new(1, 13, 1, true);
        let output = Output::from(RequiredOutput::Gbr8([65, 49]));
        let planes = [(65, 49); 2];
        let surface = |out, code, color, planes: &[(usize, usize)]| {
            Surface::checked(
                out,
                u32::from_be_bytes(code),
                (65, 49),
                planes,
                color,
                DisplayBounds::new(24, 24),
            )
        };
        let convert = |color| ColorConversion::new(color, DefaultMatrix::Bt709);
        let check = |out, code, color, planes: &[(usize, usize)]| {
            surface(out, code, convert(color), planes)
        };
        let p3 = check(output, *b"444f", VideoColor::new(12, 13, 0, true), &planes).unwrap();
        assert_eq!(p3.program.output[3], 4);
        assert_eq!(p3.program.input[3], Components::Gbr as u32);
        for color in [
            convert(VideoColor::default()).with_container(Some(full)),
            convert(VideoColor {
                full_range: None,
                ..full
            })
            .with_container(Some(full)),
            convert(full).with_container(Some(yuv)),
            convert(VideoColor::new(1, 13, 0, false)),
        ] {
            assert!(matches!(
                surface(output, *b"444f", color, &planes),
                Err(Failure::Color)
            ));
        }
        assert!(matches!(
            check(
                Output::from(RequiredOutput::Gbr8([64, 49])),
                *b"444f",
                full,
                &planes
            ),
            Err(Failure::Dimensions)
        ));
        assert!(matches!(
            check(output, *b"444f", full, &[(65, 49); 3]),
            Err(Failure::PixelFormat)
        ));
        let gbr = check(output, *b"444f", full, &planes).unwrap();
        assert_eq!(gbr.program.input, [0, 0, 1, Components::Gbr as u32]);
        assert!(gbr.alpha.is_none());
        let ordinary = check(Output(RequiredOutput::Native), *b"444f", yuv, &planes).unwrap();
        assert_eq!(ordinary.program.input[3], Components::Yuv as u32);
        for (out, color) in [(Output(RequiredOutput::Native), full), (output, yuv)] {
            assert!(matches!(
                check(out, *b"444f", color, &planes),
                Err(Failure::Color)
            ));
        }
        for code in [*b"444v", *b"420f", *b"xf44", *b"BGRA"] {
            assert!(matches!(
                check(output, code, full, &planes),
                Err(Failure::PixelFormat)
            ));
        }
        assert!(matches!(
            check(output, *b"444f", full, &[(65, 49), (64, 49)]),
            Err(Failure::Dimensions)
        ));
        assert!(matches!(
            check(output, *b"444f", full, &planes[..1]),
            Err(Failure::PixelFormat)
        ));
    }

    #[test]
    fn decline_ambiguous_layouts_ranges_and_unsupported_transforms() {
        let yuv = VideoColor::new(9, 18, 9, false);
        assert!(matches!(
            program(b"BGRA", (33, 25), yuv),
            Err(Failure::PixelFormat)
        ));
        assert!(matches!(
            program(b"xf20", (33, 25), yuv),
            Err(Failure::Color)
        ));
        for matrix in [0, 10, 14] {
            assert!(matches!(
                program(b"x420", (33, 25), VideoColor::new(9, 18, matrix, false)),
                Err(Failure::Color)
            ));
        }
        for dimensions in [(0, 0), (8192, 8192), (usize::MAX, 1)] {
            assert!(matches!(
                Surface::checked(
                    Output(RequiredOutput::Native),
                    u32::from_be_bytes(*b"420v"),
                    dimensions,
                    &[dimensions; 2],
                    ColorConversion::new(yuv, DefaultMatrix::Bt709),
                    DisplayBounds::new(64, 64)
                ),
                Err(Failure::Dimensions)
            ));
        }
    }
}
