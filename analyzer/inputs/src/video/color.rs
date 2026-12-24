//! Coded colour independent of pixel reconstruction. A display-only backend
//! must resolve the same parameter-set and picture generations as a probe.
use analyzer_core::{AnalysisSession, FrameId, VideoColor};
use codec_av1::seq::Av1ColorConfig;
use codec_common::video::VideoConfig;
use codec_h26x::VideoSignal;
use media_core::MediaFrame;

use crate::{Movie, codecs};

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

/// Fields known without decoding pixels. Do not treat a display attachment
/// as proof of what was signalled in the compressed sample.
pub fn indexed_video_color(session: &AnalysisSession, id: FrameId) -> Option<VideoColor> {
    match session.frame(id)?.codec.id()? {
        codecs::AVC_ID | codecs::HEVC_ID => session.picture_references(id)?.color,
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
            let MediaFrame::VideoConfig { config, .. } = session.mp4_config(id)? else {
                return None;
            };
            let VideoConfig::Vp9(vp9) = config.as_ref() else {
                return None;
            };
            let record = &vp9.vpcc;
            Some(VideoColor::new(
                record.colour_primaries.as_u8().into(),
                record.transfer_characteristics.as_u8().into(),
                record.matrix_coefficients.as_u8().into(),
                record.video_full_range_flag,
            ))
        }
        _ => None,
    }
}
