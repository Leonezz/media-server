mod av2;
mod mp4;
mod plan;
pub use analyzer_core::export::*;
pub(crate) use plan::ExportIndex;
use plan::Layout;

use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, FrameKind, SessionOrigin, index::SessionIndex,
};

impl SessionIndex {
    fn selected_av2_point(&self) -> bool {
        self.container_configs
            .video_assembly
            .requested_av2_operating_point()
            .is_some()
    }
}

impl ClipExporter for SessionIndex {
    fn supports_keyframe_alignment(&self) -> bool {
        // A bare VVC/AV2 key marks the first coded NAL/OBU. Rewinding to
        // that unit would omit its delimiter and preceding parameters.
        !self.selected_av2_point()
            && !matches!(
                self.format,
                crate::formats::VVC_ANNEX_B | crate::formats::AV2_OBU
            )
    }

    fn capability(&self, session: &AnalysisSession) -> ExportCapability {
        use ExportCapability::*;
        match (session.origin, session.format) {
            (
                SessionOrigin::Recording,
                crate::formats::FLV
                | crate::formats::AVC_ANNEX_B
                | crate::formats::HEVC_ANNEX_B
                | crate::formats::VVC_ANNEX_B
                | crate::formats::AV1_OBU
                | crate::formats::AV2_OBU
                | crate::formats::IVF
                | crate::formats::ADTS
                | crate::formats::MP3
                | crate::formats::AC3
                | crate::formats::EAC3,
            ) => Original,
            (SessionOrigin::Recording, crate::formats::MP4) if self.selected_av2_point() => {
                Original
            }
            (SessionOrigin::Reconstructed, crate::formats::FLV) => Reconstructed,
            (_, crate::formats::MP4) if self.container_configs.mp4.has_samples() => Remux,
            _ => Unavailable,
        }
    }
    fn prepare(
        &self,
        session: &AnalysisSession,
        request: ExportRequest,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<PreparedExport> {
        plan::prepare(self, session, request, checkpoint)
    }
}
impl ClipWriter for Layout {
    fn write(
        &self,
        session: &AnalysisSession,
        plan: &ExportPlan,
        mut output: &mut dyn Destination,
    ) -> AnalyzerResult<usize> {
        let source = &session.source;
        let start = plan.output.start_frame;
        let end = plan.output.end_frame;
        let media = session.frames.range(start..=end);
        let raw =
            |output: &mut dyn std::io::Write, frame: &crate::MediaFrame| -> AnalyzerResult<()> {
                output.write_all(&source.slice_bytes(frame.byte_range.clone())?)?;
                Ok(())
            };
        match self {
            Layout::Original => {
                std::io::copy(&mut source.reader(), &mut output)?;
            }
            Layout::Mp4(movie) => return mp4::emit(session, plan.output, movie, &mut output),
            Layout::Av2Point(point) => {
                return av2::emit(session, *point, plan.output, output, &mut || Ok(()));
            }
            Layout::Av2AnnexB(stream) => {
                return stream.emit(session, plan.output, output, &mut || Ok(()));
            }
            Layout::Flv { header, configs } => {
                output.write_all(&source.slice_bytes(0..*header)?)?;
                output.write_all(&[0; flv_formats::file::PreviousTagSize::LEN])?;
                let mut last = None;
                for frame in configs
                    .iter()
                    .map(|id| &session.frames[id.0 as usize])
                    .chain(media)
                {
                    if last == Some(&frame.byte_range) {
                        continue;
                    }
                    last = Some(&frame.byte_range);
                    let bytes = source.slice_bytes(frame.byte_range.clone())?;
                    if !plan::valid_tag(&bytes, bytes.len()) {
                        return Err(AnalyzerError::InvalidRange(
                            "truncated or invalid FLV tag".into(),
                        ));
                    }
                    output.write_all(&bytes)?;
                    output.write_all(&(bytes.len() as u32).to_be_bytes())?;
                }
            }
            Layout::Ivf { header } => {
                output.write_all(header)?;
                for frame in media {
                    raw(output, frame)?;
                }
            }
            Layout::AnnexB { prefix, span } => {
                for frame in session
                    .frames
                    .range(..*prefix)
                    .filter(|frame| frame.kind == FrameKind::Config)
                {
                    raw(output, frame)?;
                }
                output.write_all(source.slice(span.clone())?)?;
            }
            Layout::Raw => {
                if plan.config_count > 0 {
                    for frame in session
                        .frames
                        .range(..start)
                        .filter(|frame| frame.kind == FrameKind::Config)
                    {
                        raw(output, frame)?;
                    }
                }
                for frame in media {
                    raw(output, frame)?;
                }
            }
        }
        Ok(plan.total_bytes)
    }
}
