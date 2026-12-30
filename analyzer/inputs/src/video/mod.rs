//! The reader owns the envelope. A binding supplies its access-unit
//! reader, syntax, presentation timeline and preview requirements. There
//! is no process-wide registration or decoder dependency.
mod av1;
mod color;
pub use color::{
    av1_signal, av2_signal, h26x_signal, indexed_video_color, prores_signal, vp9_signal,
};
pub use prores::{indexed_prores_header, prores_framing};
pub use vp::Vp9Restart;
mod demuxed;
mod elementary;
pub use demuxed::{DemuxedVideo, VideoInput, VideoRecord};
pub(crate) use elementary::{av2_unit_len, trace_av2_ivf, trace_vvc_annex_b};
mod nal;
mod prores;
pub use nal::{AvcUnit, avc_units, hevc_unit_bytes, supports_avc_preview_format};
pub(crate) use nal::{NAL_WATCHES, avc_picture_access, length_width_field};
#[cfg(test)]
mod tests;
mod vp;

use crate::index::BuiltinSession;
use crate::index::parameters::{SampleContext, VideoParameters};
use analyzer_core::inspect::{RecordRole, SyntaxProfile, SyntaxScope, UnitProfile, UnitRole};
use analyzer_core::{
    CodecId, CodecKind, FrameId, FrameKind, InspectTarget, PayloadKind, SnapshotVec, SubUnit,
    SubUnitId, SubUnitKind, TrackAnalyzers, TrackCapabilityReason, VideoAnalyzer,
    analysis::RegistrationError,
};
use codec_common::video::{VideoCodecCommon, VideoConfig};
use media_core::MediaFrame as Encoded;
use tokio_util::bytes::Bytes;
use wire_codec::{SyntaxNode, SyntaxTree};

type Trace = (SyntaxTree, Option<String>);
/// A codec may consult a committed assembly only for the exact unit being
/// inspected. A caller-selected frame alone is not proof of byte ownership.
#[derive(Clone, Copy)]
pub(crate) struct IndexedUnit<'a> {
    pub session: &'a crate::AnalysisSession,
    pub frame: &'a crate::MediaFrame,
    pub unit: &'a SubUnit,
}

impl<'a> IndexedUnit<'a> {
    pub(crate) fn new(
        session: &'a crate::AnalysisSession,
        frame: &'a crate::MediaFrame,
        target: InspectTarget,
        id: SubUnitId,
    ) -> Option<Self> {
        let unit = session.sub_unit(id)?;
        (unit.frame_id == frame.id
            && unit.inspect_target == target
            && frame.sub_units.contains(&id))
        .then_some(Self {
            session,
            frame,
            unit,
        })
    }
}

type Mount = fn(
    &crate::AnalysisSession,
    &crate::MediaFrame,
    usize,
    &Bytes,
    &mut SyntaxTree,
) -> Option<String>;

/// An elementary unit without a length prefix and an enveloped sample
/// have different grammars, even with the same underlying codec.
/// Missing width in a declared sample must not imply a four-byte prefix.
#[derive(Clone, Copy)]
pub(crate) enum Framing {
    Unit,
    Sample(Option<u8>),
}

/// Coordinates and display semantics are owned by the same grammar that
/// produces the tree. A body-only grammar excludes its physical prefix.
#[derive(Debug)]
pub(crate) struct Syntax {
    pub target: InspectTarget,
    badge: &'static str,
    role: RecordRole,
    payload: PayloadKind,
    embeds_units: bool,
    watches: &'static [&'static str],
    pub prefix: usize,
    pub trace: fn(Bytes, &VideoParameters) -> Trace,
    pub indexed: Option<fn(Bytes, IndexedUnit<'_>) -> Trace>,
    // A shared configuration may be inspected without any track context.
    pub standalone: Option<fn(Bytes) -> Trace>,
}

impl Syntax {
    const fn new(
        target: InspectTarget,
        badge: &'static str,
        role: RecordRole,
        trace: fn(Bytes, &VideoParameters) -> Trace,
    ) -> Self {
        Self {
            target,
            badge,
            role,
            payload: PayloadKind::Binary,
            embeds_units: false,
            watches: &[],
            prefix: 0,
            trace,
            indexed: None,
            standalone: None,
        }
    }
    pub fn profile(&self) -> SyntaxProfile {
        SyntaxProfile {
            scope: SyntaxScope::Codec,
            badge: self.badge,
            role: self.role,
            payload: self.payload,
            embeds_units: self.embeds_units,
            watches: self.watches,
            ..Default::default()
        }
    }
}

type PreviewCheck = fn(&VideoConfig) -> Option<TrackCapabilityReason>;

#[derive(Debug)]
pub(crate) struct Binding {
    pub codec: CodecKind,
    /// Only codecs carried by the streaming adapters have a common ID.
    pub common: Option<VideoCodecCommon>,
    install: fn(&mut TrackAnalyzers, CodecId) -> Result<(), RegistrationError>,
    create: fn() -> Box<dyn AccessUnits>,
    // None means no decoder exists, even if the container has no transport config.
    limit: Option<PreviewCheck>,
    pub configuration: Option<Syntax>,
    syntax: &'static [Syntax],
    unit: fn(SubUnitKind) -> Option<UnitProfile>,
    pub roots: &'static [&'static str],
    pub sample: fn(Bytes, Framing, SampleContext<'_>) -> Trace,
    pub contextual: fn(&SyntaxNode, &SyntaxNode, &[u8]) -> Option<SubUnitKind>,
    pub mount: Option<Mount>,
}

fn install<T: VideoAnalyzer + Default + Clone>(
    analyzers: &mut TrackAnalyzers,
    id: CodecId,
) -> Result<(), RegistrationError> {
    analyzers.register_video(id, T::default())
}
fn create<T: AccessUnits + Default + 'static>() -> Box<dyn AccessUnits> {
    Box::<T>::default()
}

impl Binding {
    fn id(&self) -> CodecId {
        self.codec.id().expect("registered video identity")
    }
    pub fn preview_limit(&self, config: Option<&Encoded>) -> Option<TrackCapabilityReason> {
        let Some(check) = self.limit else {
            return Some(TrackCapabilityReason::NoPreviewDecoder {
                codec: self.codec.clone(),
            });
        };
        // An in-band parameter set can make a sample decodable later.
        let Some(Encoded::VideoConfig { config, .. }) = config else {
            return None;
        };
        if Some(VideoCodecCommon::from(config.as_ref())) != self.common {
            return Some(TrackCapabilityReason::InvalidDecoderConfig {
                code: "incompatible_video_config".into(),
            });
        }
        check(config)
    }
    pub fn syntax(&self, target: InspectTarget) -> Option<&Syntax> {
        self.configuration
            .iter()
            .chain(self.syntax)
            .find(|entry| entry.target == target)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Bindings(&'static [Binding]);
impl Default for Bindings {
    fn default() -> Self {
        static BUILTINS: &[Binding] = &[
            nal::AVC,
            nal::HEVC,
            elementary::VVC,
            vp::VP8,
            vp::VP9,
            av1::AV1,
            elementary::AV2,
            prores::PRORES,
        ];
        Self(BUILTINS)
    }
}
impl Bindings {
    pub fn codecs(self) -> impl Iterator<Item = &'static CodecKind> {
        self.0.iter().map(|b| &b.codec)
    }

    pub fn install(self, into: &mut TrackAnalyzers) -> Result<(), RegistrationError> {
        // Only publish the complete set. A collision must not leave a
        // partly installed source, even when another provider precedes it.
        let mut candidate = into.clone();
        for (index, b) in self.0.iter().enumerate() {
            (b.install)(&mut candidate, b.id())?;
            if let Some(prior) = self.0[..index]
                .iter()
                .find(|other| b.common.is_some() && other.common == b.common)
            {
                return Err(RegistrationError::DuplicateInput {
                    first: prior.id(),
                    second: b.id(),
                });
            }
        }
        *into = candidate;
        Ok(())
    }
    pub fn get(self, codec: &CodecKind) -> Option<&'static Binding> {
        let id = codec.id()?;
        self.0.iter().find(|b| b.id() == id)
    }
    pub fn identify(self, common: VideoCodecCommon) -> CodecKind {
        self.0
            .iter()
            .find(|b| b.common == Some(common))
            .map_or_else(
                || CodecKind::Unknown(common.get_codec_name().to_owned()),
                |b| b.codec.clone(),
            )
    }
    pub fn from_session(s: &crate::AnalysisSession) -> Self {
        s.builtin()
            .map(|s| s.container_configs.video)
            .unwrap_or_default()
    }
    pub fn inspector(
        self,
        codec: Option<&CodecKind>,
        target: InspectTarget,
    ) -> Option<&'static Syntax> {
        if let Some(codec) = codec {
            return self.get(codec)?.syntax(target);
        }
        self.0.iter().find_map(|b| b.syntax(target))
    }
    pub fn unit(self, kind: SubUnitKind) -> Option<UnitProfile> {
        self.0.iter().find_map(|b| (b.unit)(kind))
    }
    pub fn contextual(
        self,
        root: &SyntaxNode,
        node: &SyntaxNode,
        enclosing: &[u8],
    ) -> Option<SubUnitKind> {
        self.0
            .iter()
            .find_map(|b| (b.contextual)(root, node, enclosing))
    }
}

/// Physical payload coordinates. A failed read may retain known unit
/// boundaries, but it cannot promote a sample to a random access point.
pub(crate) struct Packet<'a> {
    pub bytes: Bytes,
    pub start: usize,
    pub id: FrameId,
    pub kind: FrameKind,
    pub framing: Framing,
    pub truncated: bool,
    pub units: &'a mut SnapshotVec<SubUnit>,
    pub children: &'a mut Vec<SubUnitId>,
}

impl Packet<'_> {
    fn append(&mut self, kind: SubUnitKind, target: InspectTarget, label: &str) {
        let id = SubUnitId(self.units.len() as u32);
        self.units.push(SubUnit {
            id,
            frame_id: self.id,
            kind,
            inspect_target: target,
            byte_range: self.start..self.start + self.bytes.len(),
            label: format!("{label} ({}B)", self.bytes.len()),
        });
        self.children.push(id);
    }
}

/// A capped reader indexes one final byte range without interpreting it.
/// Use that same boundary for diagnostics and on-demand packet inspection.
pub(crate) fn uninspected_tail<'a>(
    units: &'a SnapshotVec<SubUnit>,
    children: &[SubUnitId],
) -> Option<&'a SubUnit> {
    units
        .get(children.last()?.0 as usize)
        .filter(|unit| unit.kind == crate::units::UNINSPECTED_TAIL)
}

/// Returned by the grammar that actually consumed a declaration or sample.
/// Standalone units and readers without a length prefix produce no event.
pub(crate) enum PrefixRead {
    Declaration {
        field: wire_codec::FieldSpec,
        width: Option<u8>,
    },
    Sample {
        field: wire_codec::FieldSpec,
        failures: analyzer_core::LengthFailures,
    },
}

pub(crate) struct Outcome {
    pub kind: FrameKind,
    pub damaged: bool,
    pub dimensions: Option<(u32, u32)>,
    pub prefix: Option<PrefixRead>,
    pub hevc_base_vcl: Option<(SubUnitId, codec_hevc::nalu::HevcNaluType)>,
    pub preview_limit: Option<TrackCapabilityReason>,
}
impl Outcome {
    fn new(kind: FrameKind, damaged: bool) -> Self {
        Self {
            kind,
            damaged,
            dimensions: None,
            prefix: None,
            hevc_base_vcl: None,
            preview_limit: None,
        }
    }
}
trait AccessUnits: std::fmt::Debug + Send + Sync {
    fn read(&mut self, packet: Packet<'_>) -> Outcome;
    fn invalidate(&mut self) {}
    fn negotiated(&mut self, _config: &VideoConfig) {}
}

/// Local to one track and its current coding. A description change
/// constructs a fresh parser. A discontinuity invalidates its dependencies.
#[derive(Debug, Default)]
pub(crate) struct Track {
    active: Option<(CodecId, Box<dyn AccessUnits>)>,
}
impl Track {
    pub fn invalidate(&mut self) {
        if let Some((_, reader)) = &mut self.active {
            reader.invalidate();
        }
    }
    pub fn index(&mut self, binding: Option<&Binding>, packet: Packet<'_>) -> Outcome {
        let Some(binding) = binding else {
            self.active = None;
            return Outcome::new(packet.kind, packet.truncated);
        };
        let id = binding.id();
        if packet.kind == FrameKind::Config
            || self.active.as_ref().is_some_and(|(prior, _)| *prior != id)
        {
            self.active = None;
        }
        let (_, reader) = self.active.get_or_insert_with(|| (id, (binding.create)()));
        let truncated = packet.truncated;
        let mut result = reader.read(packet);
        result.damaged |= truncated;
        if result.damaged {
            reader.invalidate();
            if result.kind == FrameKind::VideoKey {
                result.kind = FrameKind::VideoDelta;
            }
        }
        result
    }
}

fn trace<T, E: std::fmt::Display>(report: wire_codec::InspectReport<T, E>) -> Trace {
    (report.tree, report.parsed.err().map(|e| e.to_string()))
}
