//! A FLAC frame can inherit precision from STREAMINFO. Inspection always
//! uses the declaration belonging to the selected frame, even after a seek.
use super::*;
use crate::{MovieInventory, ingest::presentation::Producers};
use analyzer_core::{
    AnalysisSession, AnalyzerResult, AudioAnalyzer, AudioProperties, AudioTiming, RecordContext,
    presentation::PresentationIndex,
};
use codec_flac::{Frame, Metadata};
use yams_diagnostics::DiagnosticReport;

pub(super) const BINDING: Binding = Binding {
    codec: FLAC,
    common: &[AudioCodecCommon::FLAC],
    packet_layout: |_| Some(PacketLayout::default()),
    sample: Some(&FRAME),
    mp4_config: Some(&METADATA),
    framing: None,
    flv: None,
    independent: None,
    demuxed: None,
    install: |providers, binding| {
        providers
            .register_audio(binding.id(), Flac::default())
            .expect("unique FLAC provider");
    },
    limit: |_| Some(crate::codecs::FLAC_PREVIEW_LIMIT),
};

const METADATA: Syntax = Syntax {
    kind: units::FLAC_METADATA,
    target: targets::FLAC_METADATA,
    label: "FLAC metadata",
    badge: "FLAC",
    configuration: true,
    watches: &[
        "sample_rate",
        "channels_minus_one",
        "bits_per_sample_minus_one",
        "total_samples",
    ],
    contextual: None,
    trace: |bytes, _| {
        let report = Metadata::inspect_bytes(bytes);
        (
            report.tree,
            report
                .parsed
                .err()
                .map(|e| DiagnosticReport::capture(&e).to_string()),
        )
    },
};
const FRAME: Syntax = Syntax {
    kind: units::FLAC_FRAME,
    target: targets::FLAC_FRAME,
    label: "FLAC frame",
    badge: "FLAC",
    configuration: false,
    watches: &[
        "blocking_strategy",
        "block_size_code",
        "channel_assignment",
        "bit_depth_code",
        "crc16",
    ],
    contextual: Some(|root, node| {
        root.desc == Frame::F.encoded.descriptor() && node.desc == Frame::F.body.descriptor()
    }),
    trace: |bytes, context| {
        let TraceContext::Flac(info) = context else {
            return (
                SyntaxTree::default(),
                Some("FLAC frame requires its STREAMINFO".into()),
            );
        };
        let report = Frame::inspect_bytes_with(bytes, info);
        (
            report.tree,
            report
                .parsed
                .err()
                .map(|e| DiagnosticReport::capture(&e).to_string()),
        )
    },
};

#[derive(Default, Clone, Debug)]
struct Flac {
    configs: Producers,
}
impl AudioAnalyzer for Flac {
    fn properties(
        &self,
        s: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<AudioProperties> {
        if frame.is_corrupted || frame.kind != FrameKind::Audio {
            return None;
        }
        let config = s.mp4_description(frame.id)?.flac_config()?;
        Some(AudioProperties {
            programs: Vec::new(),
            sample_rate: Some(config.format().sample_rate().get()),
            channels: Some(config.format().channels().into()),
            bit_rate: None,
        })
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        const {
            &[ViewDescriptor {
                key: Key::literal("flac-clock"),
                title: "FLAC block sizes and sample clock",
                kind: ViewKind::AudioTiming,
            }]
        }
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
