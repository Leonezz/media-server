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

/// AV2 Table 6.13 is resolved once by the codec. The MP4 sample entry's
/// nclx declaration belongs to the independent container colour path.
pub fn av2_signal(color: codec_av2::content::Av2Color) -> VideoColor {
    use codec_av2::content::{Av2MatrixCoefficients, Av2TransferCharacteristics};
    // AV2 §6.10.6 reserves transfer 15, even though H.273 assigns it to
    // BT.2020. The raw AV2 values remain available on the typed frame.
    VideoColor {
        primaries: Some(color.primaries.as_u8().into()),
        transfer: match color.transfer {
            Av2TransferCharacteristics::Cicp(code) => Some(code.as_u8().into()),
            _ => None,
        },
        matrix: (color.matrix != Av2MatrixCoefficients::Reserved3)
            .then_some(color.matrix.as_u8().into()),
        full_range: Some(color.full_range),
    }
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
        codecs::AVC_ID | codecs::HEVC_ID | codecs::VVC_ID => session.picture_references(id)?.color,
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
        codecs::AV2_ID => {
            use crate::ingest::elementary::{FrameSyntax, assemblies};
            // A trigger can release an earlier implicit picture. Follow its
            // actual producer, including when one IVF record holds several TUs.
            let graph = session.presentation();
            let mut displays = graph.displays_for_record(id);
            let target = match displays.next() {
                Some(event) if displays.next().is_none() => event.target.ok()?,
                Some(_) => return None,
                None => graph.sole_reconstruction(id)?,
            };
            let producer = graph.action(graph.picture(target)?.producer)?;
            let first = *producer.units.first()?;
            let frame = assemblies(session)?
                .for_unit(first)
                .find(|f| f.coded.start == first.0 as usize)?;
            let FrameSyntax::Av2 { color, .. } = frame.syntax else {
                return None;
            };
            if let Some(color) = color {
                return Some(av2_signal(color));
            }
            // MP4 forbids an in-sample CI. Without nclx, the activated
            // configuration may still carry colour from the selected LCR or
            // OPS. Bind it to the producer, never to a later display trigger.
            use crate::MovieInventory;
            if session.mp4_description(producer.record)?.color.is_some() {
                return None;
            }
            let MediaFrame::VideoConfig { config, .. } = session.mp4_config(producer.record)?
            else {
                return None;
            };
            let VideoConfig::Av2(active) = config.as_ref() else {
                return None;
            };
            active.color().map(av2_signal)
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
