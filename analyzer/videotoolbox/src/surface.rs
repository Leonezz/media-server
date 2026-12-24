//! Negotiate the decoded Y and CbCr planes and validate their geometry.
//! No base-address lock or CPU access to the decoder's storage is needed.
use objc2_core_foundation::{CFArray, CFNumber, CFRetained};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount, CVPixelBufferGetWidth,
    CVPixelBufferGetWidthOfPlane,
};
use objc2_metal::MTLPixelFormat;

use analyzer_playback::{ColorConversion, DisplayMapping, display::DisplayBounds};

use super::{Failure, media::valid_size};

#[derive(Clone, Copy)]
struct Format {
    code: u32,
    depth: u32,
    full: bool,
    shift: [u32; 2],
}

impl Format {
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
    Format::new(b"x422", 10, false, [1, 0]),
    Format::new(b"xf22", 10, true, [1, 0]),
    Format::new(b"422v", 8, false, [1, 0]),
    Format::new(b"422f", 8, true, [1, 0]),
    Format::new(b"x444", 10, false, [0, 0]),
    Format::new(b"xf44", 10, true, [0, 0]),
    Format::new(b"444v", 8, false, [0, 0]),
    Format::new(b"444f", 8, true, [0, 0]),
];

pub(super) fn formats() -> CFRetained<CFArray<CFNumber>> {
    CFArray::from_retained_objects(&FORMATS.map(|format| CFNumber::new_i32(format.code as i32)))
}

#[derive(Clone, Copy)]
pub(super) struct Plane {
    pub width: usize,
    pub height: usize,
    pub format: MTLPixelFormat,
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
    pub program: Program,
}

impl Surface {
    pub fn new(
        buffer: &CVPixelBuffer,
        color: ColorConversion,
        bounds: DisplayBounds,
    ) -> Result<Self, Failure> {
        let code = CVPixelBufferGetPixelFormatType(buffer);
        let width = CVPixelBufferGetWidth(buffer);
        let height = CVPixelBufferGetHeight(buffer);
        if CVPixelBufferGetPlaneCount(buffer) != 2 {
            return Err(Failure::PixelFormat);
        }
        let planes = [0, 1].map(|i| {
            (
                CVPixelBufferGetWidthOfPlane(buffer, i),
                CVPixelBufferGetHeightOfPlane(buffer, i),
            )
        });
        Self::checked(code, (width, height), planes, color, bounds)
    }

    fn checked(
        code: u32,
        (width, height): (usize, usize),
        planes: [(usize, usize); 2],
        color: ColorConversion,
        bounds: DisplayBounds,
    ) -> Result<Self, Failure> {
        let f = FORMATS
            .iter()
            .find(|f| f.code == code)
            .ok_or(Failure::PixelFormat)?;
        if width > 8192 || height > 8192 || !valid_size(width as i32, height as i32) {
            return Err(Failure::Dimensions);
        }
        let [sx, sy] = f.shift;
        let chroma = (width.div_ceil(1 << sx), height.div_ceil(1 << sy));
        if planes != [(width, height), chroma] {
            return Err(Failure::Dimensions);
        }
        let (w, h) = bounds
            .fit(width as u32, height as u32)
            .ok_or(Failure::Dimensions)?;
        if w * h > 1920 * 1080 {
            return Err(Failure::Dimensions);
        }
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
        let (kr, kb) = matrix.luma_weights().ok_or(Failure::Color)?;
        let chroma_coefficients = matrix.chroma_coefficients().ok_or(Failure::Color)?;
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
            program: Program {
                output: [w, h, f.depth, mapping],
                input: [sx, sy, u32::from(f.full), 0],
                chroma: chroma_coefficients,
                luma: [kr, kb, 0., 0.],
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
            u32::from_be_bytes(*code),
            (65, 49),
            [(65, 49), uv],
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
                    u32::from_be_bytes(*b"420v"),
                    dimensions,
                    [dimensions; 2],
                    ColorConversion::new(yuv, DefaultMatrix::Bt709),
                    DisplayBounds::new(64, 64)
                ),
                Err(Failure::Dimensions)
            ));
        }
    }
}
