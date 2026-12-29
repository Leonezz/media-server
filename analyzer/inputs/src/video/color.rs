//! Coded colour independent of pixel reconstruction. A display-only backend
//! must resolve the same parameter-set and picture generations as a probe.
use analyzer_core::{AnalysisSession, FrameId, VideoColor};
use codec_av1::seq::Av1ColorConfig;
use codec_common::video::VideoConfig;
use codec_h26x::VideoSignal;
use codec_vp9::{
    config::VpCodecConfigurationRecord,
    header::{Vp9ColorConfig, Vp9ColorSpace},
};
use media_core::MediaFrame;

use crate::{Movie, codecs};

/// Keep the full-range JFIF matrix distinct from an untagged YCbCr
/// record. Identity means native planes are in G, B, R order.
pub fn jpeg_signal(color: codec_jpeg::ColorInterpretation) -> Option<VideoColor> {
    use codec_jpeg::ColorInterpretation as Color;
    use wire_codec::cicp::CicpMatrixCoefficients as Matrix;

    let matrix = match color {
        Color::Grayscale | Color::ConventionalYCbCr | Color::AdobeYCbCr => None,
        Color::JfifYCbCr => Some(Matrix::Bt601),
        Color::RgbIdentifiers | Color::AdobeRgb => Some(Matrix::Identity),
        Color::AdobeCmyk | Color::AdobeYcck => return None,
    };
    Some(VideoColor {
        matrix: matrix.map(|m| u16::from(m.as_u8())),
        full_range: Some(true),
        ..VideoColor::default()
    })
}

pub fn prores_signal(h: &codec_prores::FrameHeader) -> VideoColor {
    // RDD 36 reserves both 0 and 2 for unspecified values in all three
    // fields. Matrix 0 does not establish a GBR identity transform here.
    let known = |v: u8| (!matches!(v, 0 | 2)).then_some(u16::from(v));
    VideoColor {
        primaries: known(h.color_primaries),
        transfer: known(h.transfer_characteristic),
        matrix: known(h.matrix_coefficients),
        full_range: None,
    }
}

/// H.262 transmits the three colour codes together. A missing display
/// extension does not declare any one set of primaries or coefficients.
pub fn h262_signal(colour: Option<codec_mpeg_video::h262::ColourDescription>) -> VideoColor {
    VideoColor {
        primaries: colour.map(|c| u8::from(c.colour_primaries).into()),
        transfer: colour.map(|c| u8::from(c.transfer_characteristics).into()),
        matrix: colour.map(|c| u8::from(c.matrix_coefficients).into()),
        full_range: Some(false),
    }
}

/// MPEG-4 Visual defaults to studio range when video_signal_type is absent.
pub fn visual_signal(signal: Option<codec_mpeg_video::visual::VideoSignal>) -> VideoColor {
    let colour = signal.and_then(|s| s.colour);
    VideoColor {
        primaries: colour.map(|c| u8::from(c.colour_primaries).into()),
        transfer: colour.map(|c| u8::from(c.transfer_characteristics).into()),
        matrix: colour.map(|c| u8::from(c.matrix_coefficients).into()),
        full_range: Some(signal.is_some_and(|s| s.video_range)),
    }
}

pub fn h26x_signal(signal: VideoSignal) -> VideoColor {
    let description = signal.colour;
    VideoColor {
        primaries: description.map(|c| c.primaries.into()),
        transfer: description.map(|c| c.transfer.into()),
        matrix: description.map(|c| c.matrix.into()),
        full_range: Some(signal.full_range),
    }
}

pub fn av1_signal(color: Av1ColorConfig) -> VideoColor {
    VideoColor::new(
        color.color_primaries.as_u8().into(),
        color.transfer_characteristics.as_u8().into(),
        color.matrix_coefficients.as_u8().into(),
        color.color_range,
    )
}

pub fn vp9_signal(
    color: Vp9ColorConfig,
    config: Option<&VpCodecConfigurationRecord>,
) -> VideoColor {
    let (primaries, transfer, matrix) = color.color_space.to_cicp_triplet();
    // VP9 signals the colour space but has no separate transfer field.
    // A vpcC can specify PQ or HLG even for a BT.2020 frame header.
    VideoColor::new(
        config
            .map(|c| c.colour_primaries.as_u8())
            .filter(|&v| v != 2)
            .unwrap_or(primaries.as_u8())
            .into(),
        config
            .map(|c| c.transfer_characteristics.as_u8())
            .filter(|&v| v != 2)
            .unwrap_or(if color.color_space == Vp9ColorSpace::Bt2020 {
                2
            } else {
                transfer.as_u8()
            })
            .into(),
        match color.color_space {
            Vp9ColorSpace::Unknown => config.map_or(2, |c| c.matrix_coefficients.as_u8()),
            _ => matrix.as_u8(),
        }
        .into(),
        color.color_space == Vp9ColorSpace::Srgb
            || config.map_or(color.color_range.is_full_range(), |c| {
                c.video_full_range_flag
            }),
    )
}

/// Fields known without decoding pixels. Do not treat a display attachment
/// as proof of what was signalled in the compressed sample.
pub fn indexed_video_color(session: &AnalysisSession, id: FrameId) -> Option<VideoColor> {
    match session.frame(id)?.codec.id()? {
        codecs::AVC_ID | codecs::HEVC_ID => session.picture_references(id)?.color,
        codecs::MPEG2_VIDEO_ID => Some(h262_signal(
            super::indexed_h262_sample(session, id)?.colour(),
        )),
        codecs::MPEG4_VISUAL_ID => Some(visual_signal(
            super::indexed_visual_sample(session, id)?.signal(),
        )),
        codecs::MJPEG_ID => jpeg_signal(super::indexed_jpeg_image(session, id)?.color()?),
        codecs::PRORES_ID => {
            let (_, header) = super::indexed_prores_header(session, id)?;
            Some(prores_signal(&header))
        }
        codecs::AV1_ID => {
            let graph = session.presentation();
            let mut displays = graph.displays_for_record(id);
            let picture = graph.picture(displays.next()?.target.ok()?)?;
            if displays.next().is_some() {
                return None;
            }
            let config = graph.action(picture.producer)?.configuration?;
            Some(av1_signal(
                crate::ingest::av1::sequence(session, config)?.color_config,
            ))
        }
        codecs::VP9_ID => {
            use crate::{
                index::BuiltinSession,
                ingest::presentation::{Producers, Vp9},
            };
            let graph = session.presentation();
            let mut displays = graph.displays_for_record(id);
            let picture = displays.next()?.target.ok()?;
            if displays.next().is_some() {
                return None;
            }
            let analyzer = session.builtin()?.analyzers.video(codecs::VP9_ID)?;
            let color = (analyzer as &dyn std::any::Any)
                .downcast_ref::<Producers<Vp9>>()?
                .color(session.frame(id)?.track_id, picture)?;
            let config = match session.mp4_config(id) {
                Some(MediaFrame::VideoConfig { config, .. }) => match config.as_ref() {
                    VideoConfig::Vp9(vp9) => Some(&vp9.vpcc),
                    _ => return None,
                },
                None => None,
                _ => return None,
            };
            Some(vp9_signal(color, config))
        }
        _ => None,
    }
}
