//! Enhanced AC-3 carries a packet clock, not necessarily a single
//! six-block sync frame. The independent programme with ID 0 is the
//! default output. Preserve the inventory even before decoding PCM.
use analyzer_core::{
    AnalysisSession, AnalyzerResult, AudioAnalyzer, AudioProgramInfo, AudioProperties, AudioTiming,
    InputFormat, RecordContext, presentation::PresentationIndex,
};
use codec_ac3::{Ac3Error, Eac3Config, Eac3Packet};

use super::*;
use crate::ingest::presentation::Producers;

pub(super) const BINDING: Binding = Binding {
    codec: EAC3,
    common: &[],
    grammar: PacketGrammar::Single,
    sample: Some(&PACKET),
    mp4_config: Some(&DEC3),
    framing: None,
    flv: None,
    independent: None,
    demuxed: None,
    install: |providers, binding| {
        providers
            .register_audio(binding.id(), Enhanced::default())
            .expect("unique Enhanced AC-3 provider");
    },
    limit: |_| None,
};

const DEC3: Syntax = Syntax {
    kind: units::EC3_SPECIFIC_BOX,
    target: targets::EC3_SPECIFIC_BOX,
    label: "dec3",
    badge: "dec3",
    configuration: true,
    watches: &[
        "data_rate",
        "num_ind_sub",
        "acmod",
        "lfeon",
        "num_dep_sub",
        "chan_loc",
    ],
    contextual: None,
    trace: trace::<Eac3Config>,
};

const PACKET: Syntax = Syntax {
    kind: units::EAC3_PACKET,
    target: targets::EAC3_PACKET,
    label: "E-AC-3 packet",
    badge: "E-AC-3",
    configuration: false,
    watches: &[
        "strmtyp",
        "substreamid",
        "frmsiz",
        "fscod",
        "numblkscod",
        "bsid",
        "acmod",
        "lfeon",
        "chanmap",
    ],
    contextual: Some(|root, node| {
        (root.desc == Eac3Packet::SCHEMA.root.descriptor()
            && node.desc == Eac3Packet::F.substreams.descriptor())
        .then_some(UnitScope::Branch)
    }),
    trace: trace::<Eac3Packet>,
};

pub(crate) fn packet(raw: Bytes, config: Option<&Eac3Config>) -> Result<Eac3Packet, Ac3Error> {
    let packet = Eac3Packet::decode_exact(raw)?;
    if let Some(config) = config {
        packet.validate_config(config)?;
    }
    packet.validate_crc()?;
    Ok(packet)
}

#[derive(Default, Clone, Debug)]
struct Enhanced {
    configs: Producers,
}

impl AudioAnalyzer for Enhanced {
    fn properties(
        &self,
        s: &AnalysisSession,
        frame: &crate::MediaFrame,
    ) -> Option<AudioProperties> {
        if frame.kind != FrameKind::Audio || frame.is_corrupted {
            return None;
        }
        let bytes = s.sample_bytes(frame, Eac3Packet::MAX_BYTES).ok()?;
        let p = Eac3Packet::decode_exact(bytes).ok()?;
        let rate = p.sample_rate();
        Some(AudioProperties {
            programs: p
                .programs()
                .map(|program| AudioProgramInfo {
                    id: program.id().get(),
                    independent_channels: program.independent().channels().into(),
                    dependent_substreams: u8::try_from(program.dependents().len())
                        .expect("dependent IDs occupy three bits"),
                })
                .collect(),
            sample_rate: Some(rate),
            channels: Some(p.primary().channels().into()),
            bit_rate: Some(p.bit_rate()),
        })
    }
    fn configuration_in_sample(&self, format: InputFormat) -> bool {
        matches!(format, crate::formats::MATROSKA | crate::formats::EAC3)
    }
    fn views(&self) -> &'static [ViewDescriptor] {
        const {
            &[ViewDescriptor {
                key: Key::literal("eac3-clock"),
                title: "E-AC-3 packets and primary programme",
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
        if timing.frame.is_corrupted || timing.frame.kind != FrameKind::Audio {
            return timing.fallback_us;
        }
        let bytes = timing
            .source
            .slice_bytes(timing.frame.payload_range.clone())
            .ok()?;
        let Ok(p) = Eac3Packet::decode_exact(bytes) else {
            return timing.fallback_us;
        };
        Some((u64::from(p.samples_per_channel()) * 1_000_000).div_ceil(p.sample_rate().into()))
    }
}
