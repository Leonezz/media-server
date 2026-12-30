//! An ALAC packet inherits its default frame length, precision and
//! entropy coding parameters from the active sample description.
use super::*;
use codec_alac::{MagicCookie, Packet};
use yams_diagnostics::DiagnosticReport;

pub(super) const BINDING: Binding = Binding {
    codec: ALAC,
    common: &[],
    grammar: PacketGrammar::Mp4Only,
    sample: Some(&PACKET),
    mp4_config: Some(&COOKIE),
    framing: None,
    flv: None,
    independent: None,
    demuxed: None,
    install: |providers, binding| {
        file_audio::install(
            providers,
            binding,
            const {
                &[ViewDescriptor {
                    key: Key::literal("alac-clock"),
                    title: "ALAC packet sizes and sample clock",
                    kind: ViewKind::AudioTiming,
                }]
            },
            |desc| {
                let config = desc.alac_config()?.specific();
                Some(analyzer_core::AudioProperties {
                    programs: Vec::new(),
                    sample_rate: Some(config.sample_rate.get()),
                    channels: Some(config.num_channels.get().into()),
                    bit_rate: config.avg_bit_rate.map(|rate| rate.get()),
                })
            },
        )
    },
    limit: |_| None,
};

const COOKIE: Syntax = Syntax {
    kind: units::ALAC_COOKIE,
    target: targets::ALAC_COOKIE,
    label: "ALAC magic cookie",
    badge: "ALAC",
    configuration: true,
    watches: &[
        "frame_length",
        "bit_depth",
        "num_channels",
        "sample_rate",
        "tag",
    ],
    contextual: None,
    trace: |bytes, _| {
        let report = MagicCookie::inspect_bytes(bytes);
        (
            report.tree,
            report
                .parsed
                .err()
                .map(|e| DiagnosticReport::capture(&e).to_string()),
        )
    },
};
const PACKET: Syntax = Syntax {
    kind: units::ALAC_PACKET,
    target: targets::ALAC_PACKET,
    label: "ALAC packet",
    badge: "ALAC",
    configuration: false,
    watches: &[
        "kind",
        "explicit_count",
        "shifted_bytes",
        "escape",
        "mix_weight",
        "exceeds_max_frame_bytes",
    ],
    contextual: Some(|root, node| {
        (root.desc == Packet::F.encoded.descriptor() && node.desc == Packet::F.body.descriptor())
            .then_some(UnitScope::Branch)
    }),
    trace: |bytes, context| {
        let TraceContext::Alac(config) = context else {
            return (
                SyntaxTree::default(),
                Some("ALAC packet requires its specific configuration".into()),
            );
        };
        let report = Packet::inspect_bytes_with(bytes, config);
        (
            report.tree,
            report
                .parsed
                .err()
                .map(|e| DiagnosticReport::capture(&e).to_string()),
        )
    },
};
