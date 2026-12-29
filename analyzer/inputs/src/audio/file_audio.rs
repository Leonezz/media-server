//! File-only MP4 audio tracks share the same timing and configuration lineage.
//! Each binding supplies its own syntax, properties and view identity.
use super::*;
use crate::ingest::mp4::Mp4Description;
use crate::{MovieInventory, ingest::presentation::Producers};
use analyzer_core::{
    AnalysisSession, AnalyzerResult, AudioAnalyzer, AudioProperties, AudioTiming, RecordContext,
    presentation::PresentationIndex,
};

#[derive(Clone, Debug)]
struct FileAudioAnalyzer {
    configs: Producers,
    views: &'static [ViewDescriptor],
    properties: fn(&Mp4Description) -> Option<AudioProperties>,
}

pub(super) fn install(
    providers: &mut TrackAnalyzers,
    binding: &Binding,
    views: &'static [ViewDescriptor],
    properties: fn(&Mp4Description) -> Option<AudioProperties>,
) {
    providers
        .register_audio(
            binding.id(),
            FileAudioAnalyzer {
                configs: Producers::default(),
                views,
                properties,
            },
        )
        .expect("unique file audio provider");
}

impl AudioAnalyzer for FileAudioAnalyzer {
    fn properties(
        &self,
        s: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<AudioProperties> {
        if frame.is_corrupted || frame.kind != FrameKind::Audio {
            return None;
        }
        (self.properties)(s.mp4_description(frame.id)?)
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        self.views
    }
    fn observe(
        &mut self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<bool> {
        self.configs.record(graph, record)?;
        Ok(record.frame.kind == FrameKind::Config)
    }
    fn duration_us(&self, timing: AudioTiming<'_>) -> Option<u64> {
        timing.fallback_us
    }
}
