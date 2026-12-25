//! A ProRes record produces one output picture, including paired fields.
//! Only the file reader decides which bytes are present in the record.
mod blocks;
mod inspect;
mod sample;

pub(super) use inspect::inspect_unit;

use analyzer_core::{AnalysisSession, FrameId, MediaFrame};
use analyzer_playback::{
    BlockMap, ColorConversion, DecodedVideoFrame, DefaultMatrix, FrameError, PlaneLayout,
    VideoPlanes,
};
use codec_prores::{Alpha, Chroma, FieldOrder, ProResError, decode::decode_with_framing};

use crate::{
    errors::VideoIssue,
    replay::PictureTarget,
    video::{DecodePurpose, PictureDecoder},
};

#[derive(Default)]
pub(super) struct ProResDecoder;

impl PictureDecoder for ProResDecoder {
    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        s.presentation().has_display(id) == Some(true)
            && s.frame(id)
                .is_some_and(|f| !f.is_corrupted && !f.is_error_propagated)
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
            .map_err(|e| e.at(target.id, "prores.decode"))
    }
}

fn plane_layout(chroma: Chroma) -> PlaneLayout {
    match chroma {
        Chroma::Yuv422 => PlaneLayout::Yuv422,
        Chroma::Yuv444 => PlaneLayout::Yuv444,
    }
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
    let picture = if !target.is_corrupted || matches!(purpose, DecodePurpose::Preview(Some(_))) {
        let display = PictureTarget::display(session, target.id, purpose)?;
        if display.record != target.id {
            return Err(VideoIssue::Invalid(
                "ProRes display belongs to another record",
            ));
        }
        (purpose != DecodePurpose::Thumbnail && !target.is_corrupted && !target.is_error_propagated)
            .then_some(display.picture)
    } else {
        None
    };
    let units = session.sub_units_of(target.id);
    let [unit] = units.as_slice() else {
        return Err(VideoIssue::Invalid("Expected one ProRes frame"));
    };
    let framing = analyzer_inputs::prores_framing(unit).ok_or("Unknown ProRes record framing")?;
    let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
    let output = match decode_with_framing(bytes, framing, cancelled) {
        Err(ProResError::Cancelled) => return Err(VideoIssue::Cancelled),
        result => result?,
    };
    let header = &output.frame.header;
    let size = (
        u32::from(header.horizontal_size),
        u32::from(header.vertical_size),
    );
    let layout = plane_layout(header.chroma);
    let planes = VideoPlanes::try_from_wide(
        size,
        layout,
        output.bit_depth,
        [output.y, output.cb, output.cr],
        &mut *cancelled,
    )?;
    let planes = match (header.alpha, output.alpha) {
        (Alpha::None, None) => planes,
        (Alpha::Eight, Some(a)) => planes.with_alpha(8, a, &mut *cancelled)?,
        (Alpha::Sixteen, Some(a)) => planes.with_alpha(16, a, &mut *cancelled)?,
        _ => return Err(VideoIssue::Invalid("Inconsistent ProRes alpha plane")),
    };
    let fields = match header.order {
        FieldOrder::Progressive => "",
        FieldOrder::TopFirst => " · TFF",
        FieldOrder::BottomFirst => " · BFF",
    };
    let alpha = planes
        .alpha()
        .map_or_else(String::new, |(bits, _)| format!(" · A{bits}"));
    let label = format!(
        "ProRes · {} · {}b{alpha}{fields}",
        layout.label(),
        output.bit_depth
    );
    let color = ColorConversion::new(analyzer_inputs::prores_signal(header), DefaultMatrix::Bt709);
    Ok(DecodedVideoFrame {
        planes,
        blocks: picture.map(|picture| {
            BlockMap::new(blocks::Observation {
                source_id: session.source_id,
                revision: session.revision,
                unit: unit.id,
                picture,
                frame: output.frame,
            })
        }),
        block_error: None,
        picture_hash: None,
        color,
        pts_ms: target.pts_ms,
        label,
    })
}
