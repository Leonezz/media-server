//! One bounded interchange image per record. Geometry, native plane
//! order and supported colour models are decided before entropy decoding.
mod blocks;
mod sample;

use analyzer_core::{AnalysisSession, FrameId, InspectView, MediaFrame, SubUnit};
use analyzer_playback::{
    BlockMap, ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout,
    VideoPlanes, reconstruction::Component,
};
use codec_jpeg::{
    ColorInterpretation as Color, FrameComponent, Sampling,
    decode::{CodedImage, DecodeError},
};
use wire_codec::{InspectFocus, InspectReport};

use crate::{
    errors::VideoIssue,
    intra,
    video::{DecodePurpose, PictureDecoder, inspect_sample},
};

const SIDE: u32 = codec_jpeg::decode::BlockTrace::SIDE as u32;

#[derive(Default)]
pub(super) struct MjpegDecoder;

impl PictureDecoder for MjpegDecoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        intra::supports_thumbnail(s, id)
            && s.frame(id)
                .is_some_and(|frame| accepts_configuration(s, frame))
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        _capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
        _blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError> {
        reconstruct(session, target, purpose, &mut cancelled)
            .map_err(|e| e.at(target.id, "jpeg.decode"))
    }
}

#[derive(Debug, Clone, Copy)]
enum Components {
    Gray(u8),
    YCbCr([u8; 3], PlaneLayout),
    Rgb([u8; 3]),
}

impl Components {
    fn resolve(color: Color, components: &[FrameComponent]) -> Result<Self, VideoIssue> {
        // Sampling factors are relative. Compare the factors themselves,
        // since a cropped 1x1 image cannot distinguish 4:4:4 from 4:1:1.
        let half = |a: Sampling, b: Sampling| match (a.get(), b.get()) {
            (x, y) if x == y => Ok(false),
            (x, y) if x == 2 * y => Ok(true),
            _ => Err(VideoIssue::JpegSampling),
        };
        match (color, components) {
            (Color::Grayscale, [one]) => Ok(Self::Gray(one.id)),
            (Color::JfifYCbCr | Color::ConventionalYCbCr | Color::AdobeYCbCr, [y, cb, cr])
                if cb.horizontal == cr.horizontal && cb.vertical == cr.vertical =>
            {
                let layout =
                    if y.horizontal.get() == 4 * cb.horizontal.get() && y.vertical == cb.vertical {
                        PlaneLayout::Yuv411
                    } else {
                        let sx = half(y.horizontal, cb.horizontal)?;
                        let sy = half(y.vertical, cb.vertical)?;
                        PlaneLayout::from_subsampling(false, sx, sy)
                    };
                Ok(Self::YCbCr([y.id, cb.id, cr.id], layout))
            }
            (Color::AdobeRgb | Color::RgbIdentifiers, [r, g, b])
                if [g, b]
                    .iter()
                    .all(|c| c.horizontal == r.horizontal && c.vertical == r.vertical) =>
            {
                Ok(Self::Rgb([r.id, g.id, b.id]))
            }
            _ => Err(VideoIssue::JpegSampling),
        }
    }

    fn layout(self) -> PlaneLayout {
        match self {
            Self::Gray(_) => PlaneLayout::Monochrome,
            Self::YCbCr(_, layout) => layout,
            Self::Rgb(_) => PlaneLayout::Yuv444,
        }
    }

    /// The identity matrix consumes G, B, R in the three playback slots.
    fn index(self, component: Component) -> usize {
        match self {
            Self::Rgb(_) => [1, 2, 0][component as usize],
            _ => component as usize,
        }
    }

    fn id(self, component: Component) -> Option<u8> {
        match self {
            Self::Gray(id) => (component == Component::Y).then_some(id),
            Self::YCbCr(ids, _) | Self::Rgb(ids) => Some(ids[self.index(component)]),
        }
    }
}

fn picture_format(
    image: &codec_jpeg::JpegImage,
) -> Result<(Color, Components, analyzer_core::VideoColor), VideoIssue> {
    let color = image.color().ok_or(VideoIssue::JpegColor)?;
    let signal = analyzer_inputs::jpeg_signal(color).ok_or(VideoIssue::JpegInk(color))?;
    let components = Components::resolve(color, &image.frame().components)?;
    Ok((color, components, signal))
}

pub(super) fn accepts_configuration(session: &AnalysisSession, frame: &MediaFrame) -> bool {
    // Syntax failures are diagnosed by the decoder, not classified as an
    // unsupported colour model. A later record can change every parameter.
    analyzer_inputs::indexed_jpeg_image(session, frame.id)
        .is_none_or(|image| picture_format(&image).is_ok())
}

fn issue(error: DecodeError) -> VideoIssue {
    match error {
        DecodeError::Cancelled => VideoIssue::Cancelled,
        other => other.into(),
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    inspect_sample(
        session,
        unit,
        focus,
        cancelled,
        |bytes, offset, cancelled| {
            if analyzer_inputs::indexed_jpeg_unit(session, unit.frame_id) != Some(unit) {
                return Err("Expected one indexed JPEG image".into());
            }
            let InspectReport { parsed, tree } =
                codec_jpeg::decode::inspect(bytes.clone(), offset, cancelled);
            let diagnostic = match parsed {
                Ok(_) => None,
                Err(DecodeError::Cancelled) => return Err(VideoIssue::Cancelled),
                Err(error) => Some(issue(error).at(unit.frame_id, "jpeg.entropy")),
            };
            Ok((tree, diagnostic))
        },
    )
    .map_err(|e| e.at(unit.frame_id, "jpeg.inspect"))
}

fn reconstruct(
    session: &AnalysisSession,
    target: &MediaFrame,
    purpose: DecodePurpose,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<DecodedVideoFrame, VideoIssue> {
    if cancelled() {
        return Err(VideoIssue::Cancelled);
    }
    let picture = intra::picture(session, target, purpose)?;
    let unit =
        analyzer_inputs::indexed_jpeg_unit(session, target.id).ok_or("Expected one JPEG image")?;
    let raw = session.source.slice_bytes(unit.byte_range.clone())?;
    let coded = CodedImage::parse(raw, cancelled).map_err(issue)?;
    let image = coded.image();
    let (color, components, signal) = picture_format(image)?;
    let layout = components.layout();
    let depth = image.frame().precision as u8;
    let (width, height) = image.dimensions();
    let size = (u32::from(width), u32::from(height));
    let output = coded.decode(cancelled).map_err(issue)?;
    let planes = VideoPlanes::try_from_rows(
        size,
        layout,
        depth,
        |component| {
            let plane = &output.planes[components.index(component)];
            plane.samples.chunks_exact(plane.width)
        },
        cancelled,
    )?;
    let model = match components {
        Components::Rgb(_) => "RGB",
        _ => layout.label(),
    };
    Ok(DecodedVideoFrame {
        planes,
        blocks: picture.map(|picture| {
            BlockMap::new(blocks::Observation {
                source_id: session.source_id,
                revision: session.revision,
                unit: unit.id,
                length: unit.byte_range.len(),
                picture,
                size,
                components,
                color,
                process: output.image.process(),
                depth,
            })
        }),
        block_error: None,
        picture_hash: None,
        color: ColorConversion::new(signal, DefaultMatrix::Bt601),
        pts_ms: target.pts_ms,
        label: format!("Motion JPEG · {model} · {depth}b"),
    })
}
