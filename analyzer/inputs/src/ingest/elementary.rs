//! NAL, OBU and IVF records own the original bytes. Only committed codec
//! assemblies establish picture boundaries, configuration and output syntax.
use std::{ops::Range, sync::Arc};

use codec_av2::{
    assembly::{
        Av2AssemblyPosition, Av2CodedFrame, Av2DecodeStep, Av2OperatingPointAssembler, Av2Output,
        Av2OutputOrder, Av2RandomAccess, Av2TemporalAssembler, Av2TemporalUnit,
    },
    content::Av2Color,
    errors::Av2CodecError,
    frame::{Av2FrameSources, Av2ReferenceSnapshot, Av2ReferenceSources},
    lcr::{Av2LcrAuxiliaryType, Av2LcrXLayerInfo},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::Av2ChromaFormat,
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcAnnexBUnit, VvcApsType,
    VvcAssemblyPosition, VvcConfig, VvcNalUnit, VvcNaluType, VvcRandomAccess, VvcSyntax,
    access::{VvcFaceVideoContext, VvcHrdInput, VvcNalContext, VvcTimingContext},
    output::VvcPictureOutput,
};
use wire_codec::{
    WireDecode,
    nalu::{find_annexb_nalu_ranges, has_annexb_prefix},
};
use yams_diagnostics::{Diagnostic, ResultExt};

mod av2_metadata;
mod av2_projection;
pub use av2_projection::Av2PointBinding;
use av2_projection::Av2PointView;
pub(super) use av2_projection::{Av2Group, Av2PointCursor};
mod vvc_metadata;
mod vvc_projection;
pub use av2_metadata::{Av2FrameMetadata, Av2MetadataOrigin};
pub use codec_h26x::{
    VvcConstituentFrame, VvcFacePrediction, VvcFaceVideoSignal, VvcHashMethod, VvcNeuralMode,
    VvcSignedContentIgnore, VvcSignedContentSignal, VvcTextOperation, VvcTextPurpose,
};
pub use codec_vvc::access::{VvcColourTransformState, VvcColourVolumeStatus};
pub use codec_vvc::access::{
    VvcFaceVideoAssociation, VvcHashComponentCheck, VvcHashScope, VvcNeuralUpdateKind,
    VvcProcessingUpdateKind, VvcSignedContentAssociation,
};
pub use codec_vvc::output::{
    VvcAlphaSampleEnd, VvcAlphaState, VvcDisplayState, VvcFaceVideoRole, VvcFilmGrainState,
    VvcMaskState, VvcNeuralFilterState, VvcRegionsState, VvcTextDescriptionState,
};
pub use vvc_metadata::{
    VvcAlphaLifetime, VvcAnnotation, VvcAnnotationSources, VvcColourTransform, VvcDepth,
    VvcFaceDeclaration, VvcFaceInstance, VvcFaceRelease, VvcHashDeclaration,
    VvcInclusionDeclaration, VvcMessageReference, VvcNeuralDeclaration, VvcNeuralEntry,
    VvcNeuralRelease, VvcOmnidirectionalPresentation, VvcOptimization, VvcPacking,
    VvcPictureMetadata, VvcPresentation, VvcProcessingDeclaration, VvcSeiSource,
    VvcSequenceMetadata, VvcSignedDeclaration, VvcTextRelease, VvcTextUpdate, VvcVuiAspectRatio,
};
pub use vvc_projection::VvcProjection;

use super::IngestDraft;
pub(crate) use crate::index::references::VvcLayeredReferenceTracker;
pub use crate::index::references::{VvcPictureId, VvcResampledReference};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind,
    IndexObserver, IndexPhase, InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord,
    RecordContext, SnapshotVec, SubUnit, SubUnitId, SubUnitKind, TrackCapabilities,
    TrackCapabilityReason, TrackId, TrackKind, codecs,
    index::{
        BuiltinSession,
        references::{VvcOrderFailure, VvcReferenceIndex, VvcReferenceTracker},
    },
    presentation::{
        ActionKind, AuxiliaryPlane, Configuration, ConfigurationCause, ConfigurationId,
        MissingDependency, PictureLayer, PictureOutput, PresentationIndex,
    },
    targets, video,
};

/// The slot and seed belong to a specific output instruction, even if
/// the instruction shows a reconstruction produced by an earlier frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2GrainSource {
    pub obu: SubUnitId,
    pub slot: u8,
    pub seed: u16,
}

/// Syntax decisions in decoding order. Neither POC nor an order hint is a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameSyntax {
    Vvc {
        access: VvcRandomAccess,
        /// Effective §8.1.1 selection, even when the OPI was in an earlier AU
        /// or the transport supplied the selection externally.
        operating_point: codec_vvc::access::VvcOperatingPoint,
        layer: PictureLayer,
        poc_lsb: u16,
        /// Resolved only when the codec can commit the full DPB transition.
        poc: Option<i32>,
        output_flag: Option<bool>,
        output: PictureOutput,
        /// Active VPS (if any), SPS, PPS and the available APS snapshot.
        /// A container may not expose the parameter set origins.
        parameters: Option<Arc<[SubUnitId]>>,
        /// Earlier typed declaration used when the sets are not all in-band.
        declaration: Option<FrameId>,
        /// Physical SDI/DRI evidence. These SEIs need not survive OLS extraction.
        metadata: Option<Arc<VvcPictureMetadata>>,
    },
    Av2 {
        access: Av2RandomAccess,
        /// First physical OBU in this replay step, including earlier waiting
        /// or fully filtered temporal units. A complete stream still uses
        /// strict assembly, even with a filtered prefix.
        recording_start: Option<SubUnitId>,
        /// Only the first coded record can restart replay. A leading
        /// instruction discarded on open start still has a physical source.
        step: Av2DecodeStep,
        /// First coded OBU of the preceding TU on this uninterrupted assembly branch.
        previous: Option<SubUnitId>,
        /// A single-X replay chain, possibly sharing OPS with other layers.
        branch: Option<Av2ReplayBranch>,
        header: Av2ObuHeader,
        /// Sampling layout from this instruction's active sequence.
        chroma_format: Av2ChromaFormat,
        /// The effective LCR or container role at this instruction, including ambiguity.
        auxiliary_plane: Option<AuxiliaryPlane>,
        output: Av2Output,
        order_hint: Option<u16>,
        existing_slot: Option<u8>,
        film_grain: Option<Av2GrainSource>,
        sequence: SubUnitId,
        multi_frame: Option<SubUnitId>,
        /// Physical declaration selected directly or through embedded-layer inheritance.
        content: Option<SubUnitId>,
        /// Assigned CI colour, or the compatible selected LCR and OPS values.
        /// Container colour properties have their own evidence domain.
        color: Option<Av2Color>,
    },
}

/// A VVC picture or an AV2 frame instruction. Both ranges are indices into
/// session.sub_units, never byte offsets. One TU may contain several frames,
/// and a frame's units may occupy disjoint IVF payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameAssembly {
    /// Physical record containing the first VCL NAL or frame-bearing OBU.
    pub record: FrameId,
    /// Entire access unit (VVC) or temporal unit (AV2), including delimiters.
    pub group: Range<usize>,
    /// From the picture header or first slice through the final coded unit.
    pub coded: Range<usize>,
    pub display_size: Option<(u32, u32)>,
    /// The reconstruction backend can accept this configuration and shape.
    /// Pixel validity is only known after decoding the actual picture.
    pub reconstruction_supported: bool,
    pub syntax: FrameSyntax,
}

/// The first coded OBU of this stream's restart and its last complete TU.
/// These are positions on the original assembler branch, not X identifiers
/// that might be reused after a hole, configuration change or new sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av2ReplayBranch {
    pub restart: SubUnitId,
    pub previous: Option<SubUnitId>,
    shared_points: bool,
}

impl FrameAssembly {
    /// Replay including the full operating point syntax.
    pub fn av2_branch(&self) -> Option<Av2ReplayBranch> {
        self.av2_pixel_branch().filter(|b| !b.shared_points)
    }

    /// §6.10.1 allows unfiltered pixel reconstruction to omit OPS.
    /// The original assembly still owns validation, colour and timing.
    pub fn av2_pixel_branch(&self) -> Option<Av2ReplayBranch> {
        match self.syntax {
            FrameSyntax::Av2 { branch, .. } => branch,
            _ => None,
        }
    }

    // Waiting TUs carry original configuration and are replayed with the
    // next picture. Keep the coded group's ownership and wire spans separate.
    fn replay_units(&self) -> Range<usize> {
        let start = match self.syntax {
            FrameSyntax::Av2 {
                recording_start: Some(id),
                ..
            } => id.0 as usize,
            _ => self.group.start,
        };
        start..self.group.end
    }

    fn open_start(&self, record: &analyzer_core::MediaFrame, ivf: bool) -> bool {
        let FrameSyntax::Av2 {
            access,
            step: Av2DecodeStep::Restart,
            recording_start,
            ..
        } = self.syntax
        else {
            return false;
        };
        if !self.reconstruction_supported {
            return false;
        }
        if ivf {
            let Some(&id) = record.sub_units.first() else {
                return false;
            };
            let start = id.0 as usize;
            if start != self.group.start {
                // A waiting-only prefix in the same record can precede
                // even a full CLK restart, without making the record a key.
                return start < self.group.start && self.replay_units().contains(&start);
            }
        }
        // A subset may be ready while sibling streams still need a key.
        access == Av2RandomAccess::OpenOrSwitch
            || (access == Av2RandomAccess::RequiresContext && recording_start.is_some())
    }
}

// The two layouts belong to disjoint NAL types. Retain only a shared
// layout for a NAL that actually needed its declaring AU to inspect it.
#[derive(Debug, Clone)]
enum VvcSeiContext {
    Timing(VvcTimingContext),
    FaceVideo(VvcFaceVideoContext),
}

/// Only identifiers and syntax decisions survive ingestion, except for
/// negotiated parameter sets which have no physical NAL in the recording.
#[derive(Debug, Clone, Default)]
pub struct AssemblyIndex {
    frames: SnapshotVec<FrameAssembly>,
    // Only complete inputs have terminal batches. Each AV2 track contributes
    // one entry at its last instruction, even if its queue was empty.
    av2_point: Option<Box<Av2PointView>>,
    av2_end: Option<imbl::HashMap<FrameId, Av2EndBatch>>,
    // First coded unit of the trigger -> first coded units of earlier pictures.
    implicit: imbl::HashMap<SubUnitId, ImplicitOutputs>,
    av2_snapshots: imbl::HashMap<SubUnitId, Av2ReferenceSnapshot>,
    av2_sources: imbl::HashMap<SubUnitId, Av2FrameSources<SubUnitId>>,
    // Actual additional parameter OBUs selected by each frame. One OBU
    // may supply several tables or operating points.
    av2_parameters: imbl::HashMap<SubUnitId, Box<[SubUnitId]>>,
    av2_metadata: imbl::HashMap<SubUnitId, Arc<Av2FrameMetadata>>,
    pub(crate) vvc_references: VvcReferenceIndex,
    // An earlier POC arriving later may change a pending reconstruction's
    // colour conversion without adding a link to any published packet.
    first_vvc_colour_change: Option<FrameId>,
    vvc_history: Option<Box<vvc_metadata::history::ReleaseHistory>>,
    // Physical VCL/PH-shaped NALs discarded by §7.4.2.2 are still inspectable.
    vvc_discarded: imbl::HashSet<SubUnitId>,
    // Only changed or excluded physical units need a selection decision.
    // Rewrites keep the recipe, never a second copy of the media.
    vvc_projection: imbl::HashMap<SubUnitId, VvcProjection>,
    vvc_sei: imbl::HashMap<SubUnitId, VvcSeiContext>,
    requested_vvc_operating_point: Option<crate::VvcOperatingPoint>,
    // A malformed AU start has no committed FrameAssembly to recover later.
    vvc_missing_zero: imbl::HashSet<FrameId>,
    external_vvc: imbl::HashMap<FrameId, VvcConfig>,
    // A declaration can be complemented by in-band APS, even across AUs.
    // All-physical snapshots already live in FrameSyntax::Vvc::parameters.
    declared_vvc_slots: imbl::HashMap<SubUnitId, VvcSlots>,
    // Only restart points with earlier parameter origins need an entry.
    vvc_restarts: imbl::HashMap<FrameId, VvcSlots>,
    // The active VPS source already belongs to the first PU's parameter
    // snapshot. Share the bounded header census across its CVS starts.
    vvc_layered: imbl::HashMap<FrameId, Arc<codec_vvc::access::VvcLayerSurvey>>,
}

/// One track owns the display scheduler and the reference slots for each
/// extended layer. A broken assembler chain invalidates both together.
#[derive(Default)]
pub(super) struct Av2History {
    ivf_clock: super::ivf::Av2Clock,
    order: Av2OutputOrder<SubUnitId>,
    reconstruction: Option<codec_av2::decode::ReconstructionHistory>,
    last: Option<(Av2AssemblyPosition, SubUnitId)>,
    // A §7.4.4 leading TU advances the replay position even when it
    // contributes no instruction to the presentation graph.
    last_instruction: Option<(FrameId, SubUnitId)>,
    branches: std::collections::BTreeMap<u8, Av2ReplayBranch>,
    recording_start: Option<SubUnitId>,
    sources: std::collections::BTreeMap<u8, Av2ReferenceSources<SubUnitId>>,
}

impl Av2History {
    // AV2 §§7.3.1–7.3.2, 7.3.6 and 7.4.6. A stream joining later
    // needs its own CLK. Follow logical streams across X-ID reassignment.
    // §7.6 mode 0. Waiting prefixes, extraction and shared layer
    // configuration require the complete physical assembly order. An X31
    // OPS is shared syntax but cannot contribute picture references.
    fn branch(
        &self,
        tu: &Av2TemporalUnit,
        coded: SubUnitId,
    ) -> Option<(u8, Av2ReplayBranch, bool)> {
        let x = tu.frames().first()?.header().xlayer_id();
        if tu.waiting_xlayers() != 0
            || tu.ends_previous_multistream()
            || tu.frames().iter().any(|f| {
                f.is_discarded()
                    || f.layer_selection().is_some_and(|s| {
                        s.msdo().is_some()
                            || s.global().is_some()
                            || s.local().is_none_or(|l| l.obu().header().xlayer_id() != x)
                    })
            })
        {
            return None;
        }
        let mut shared_points = false;
        for record in tu.obus() {
            let h = record.obu.header();
            match h.obu_type {
                Av2ObuType::TemporalDelimiter | Av2ObuType::Padding => {}
                Av2ObuType::OperatingPointSet if h.xlayer_id() == GLOBAL_XLAYER_ID => {
                    shared_points = true;
                }
                // §§6.8.3, 6.10.1. Local OPS and parentless LCRs are
                // scoped to this X. A dormant LCR can also name a parent.
                _ if h.xlayer_id() != x
                    || record
                        .obu
                        .layer_configuration_record()
                        .is_some_and(|lcr| lcr.global_id().is_some()) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        let mut branch = if tu.decode_step() == Av2DecodeStep::Restart {
            Av2ReplayBranch {
                restart: coded,
                previous: None,
                shared_points: false,
            }
        } else {
            let (last, _) = self.last.as_ref()?;
            if !tu.follows(last) {
                return None;
            }
            *self.branches.get(&x)?
        };
        branch.shared_points |= shared_points;
        Some((x, branch, shared_points))
    }

    fn accepts_complete(&self, tu: &Av2TemporalUnit) -> bool {
        // Independent single-X sequences can occupy successive TUs (§7.6,
        // Annex F.3.1). Require a common declaration for a shared TU, not
        // for the accumulated set of reference and pending-output histories.
        if tu.extended_layers().nth(1).is_some() && !tu.has_multistream_declaration() {
            return false;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|(previous, _)| !tu.follows(previous))
        {
            return false;
        }
        if self.last.is_none() || tu.ends_previous_multistream() {
            return tu.is_closed_random_access();
        }
        tu.extended_layers().all(|layer| {
            let first = &layer[0];
            let previous = if tu.initial_stream_assignment().is_some() {
                first.header().xlayer_id()
            } else {
                first.stream_id()
            };
            first.header().obu_type == Av2ObuType::ClosedLoopKey
                || self.sources.contains_key(&previous)
        })
    }

    pub(super) fn has_frames(&self) -> bool {
        self.last.is_some()
    }

    pub(super) fn into_output(self) -> Av2OutputOrder<SubUnitId> {
        self.order
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// One selected or inherited parameter slot. External declarations
/// have no physical NAL in the recording.
#[derive(Debug, Clone, Copy)]
pub enum VvcRestartParameter<'a> {
    Unit(SubUnitId),
    Declared {
        record: FrameId,
        nal: &'a VvcNalUnit,
    },
}

#[derive(Debug, Clone)]
struct Av2EndBatch {
    anchor: SubUnitId,
    pending: Box<[SubUnitId]>,
}

#[derive(Debug, Clone, Default)]
struct ImplicitOutputs {
    before: Vec<SubUnitId>,
    after: Vec<SubUnitId>,
}

pub fn assemblies(session: &AnalysisSession) -> Option<&AssemblyIndex> {
    Some(&session.builtin()?.container_configs.video_assembly)
}

/// A record-level colour query is unambiguous only for one output, or
/// one reconstruction when no picture is displayed. An explicit SEF has
/// its own presentation settings. An implicit release keeps its producer's.
pub(crate) fn output_for_record(session: &AnalysisSession, id: FrameId) -> Option<&FrameAssembly> {
    let graph = session.presentation();
    let action = if let Some(event) = graph.sole_record_display(id) {
        event.target.ok()?;
        graph.display_instruction(event.id)?
    } else {
        graph.action(graph.picture(graph.sole_reconstruction(id)?)?.producer)?
    };
    assemblies(session)?.for_action(action)
}

// Local records follow the stream when an MSDO changes its physical X.
// Global records remain indexed by the current X (§§6.8 and 7.6).
fn av2_layers(frame: &Av2CodedFrame) -> impl Iterator<Item = &Av2LcrXLayerInfo> {
    frame
        .layer_selection()
        .into_iter()
        .flat_map(|selected| selected.local().into_iter().chain(selected.global()))
        .filter_map(move |source| source.xlayer_info(frame.header().xlayer_id()))
}

// AV2 §6.8.9. Keep unknown types and disagreements identifiable for
// inspection, without treating them as independent pictures.
fn av2_auxiliary_plane(frame: &Av2CodedFrame) -> Option<AuxiliaryPlane> {
    use Av2LcrAuxiliaryType as Role;
    match frame.layer_selection()?.auxiliary_type(frame.header()) {
        Ok(None) => None,
        Ok(Some(role)) => Some(match role {
            Role::Alpha => AuxiliaryPlane::Alpha,
            Role::Depth => AuxiliaryPlane::Depth,
            Role::Segmentation => AuxiliaryPlane::Segmentation,
            Role::GainMap => AuxiliaryPlane::GainMap,
            Role::Unspecified(_) => AuxiliaryPlane::Unspecified(role.as_u8()),
            Role::Reserved(_) => AuxiliaryPlane::Reserved(role.as_u8()),
        }),
        Err(_) => Some(AuxiliaryPlane::Conflicting),
    }
}

// AV2 §§6.8.10, 6.10.1 and 6.10.6. A full-stream probe selects no
// particular operating point. Only report a common description, allowing
// another applicable declaration to supply unspecified CICP components.
pub(crate) fn av2_frame_color(frame: &Av2CodedFrame, tu: &Av2TemporalUnit) -> Option<Av2Color> {
    let config = frame.config();
    if let Some(color) = config.content_obu().and_then(|_| config.color()) {
        return Some(color);
    }
    let points = tu
        .operating_point_colors()
        .iter()
        .filter(|binding| binding.applies_to(frame.header()))
        .filter_map(|binding| binding.info.color());
    let layers = av2_layers(frame).filter_map(|x| x.lcr_xlayer_color_info?.color());
    let mut colors = layers.chain(points);
    let first = colors.next()?;
    colors.try_fold(first, Av2Color::merge)
}

impl AssemblyIndex {
    pub(super) fn begin_av2(&mut self, options: crate::InputOptions) {
        self.av2_end = options.av2_complete_stream().then(imbl::HashMap::new);
        self.av2_point = options
            .av2_operating_point()
            .map(|point| Box::new(Av2PointView::new(point)));
    }

    pub(super) fn requires_av2_history(&self) -> bool {
        self.av2_complete_stream() || self.av2_point.is_some()
    }

    // AV2 §§7.1 and 7.21.5. A delimiter, a sample count or the end of
    // a movie fragment cannot by itself establish this boundary.
    pub(super) fn finish_av2(&mut self, history: Av2History) -> AnalyzerResult<()> {
        let (record, anchor) = history
            .last_instruction
            .ok_or(AnalyzerError::EmptyInput("AV2"))?;
        let batches = self.av2_end.as_mut().expect("declared complete stream");
        let pending = history.into_output().finish().into_boxed_slice();
        batches.insert(record, Av2EndBatch { anchor, pending });
        Ok(())
    }

    /// True only for a recording opened with an explicit AV2 §7.1 end.
    pub fn av2_complete_stream(&self) -> bool {
        self.av2_end.is_some()
    }

    /// A complete track has a final batch (possibly empty) at one record.
    pub(crate) fn av2_end_outputs(&self, id: FrameId) -> Option<&[SubUnitId]> {
        self.av2_end.as_ref()?.get(&id).map(|b| b.pending.as_ref())
    }

    /// Producers released by the codec around this physical instruction.
    pub(super) fn implicit_outputs(&self, trigger: SubUnitId) -> (&[SubUnitId], &[SubUnitId]) {
        self.implicit
            .get(&trigger)
            .map(|batch| (batch.before.as_slice(), batch.after.as_slice()))
            .unwrap_or_default()
    }

    /// Only an explicit recording-reader override is retained here. The
    /// effective selection, including defaults, belongs to each VVC frame.
    pub fn requested_vvc_operating_point(&self) -> Option<crate::VvcOperatingPoint> {
        self.requested_vvc_operating_point
    }

    /// §C.6 playback decision for the original NAL. Raw export and Wire
    /// inspection always use the original recording.
    pub fn vvc_projection(&self, unit: SubUnitId) -> VvcProjection {
        self.vvc_projection.get(&unit).copied().unwrap_or_default()
    }

    pub(crate) fn vvc_sei(&self, unit: SubUnitId) -> Option<VvcNalContext<'_>> {
        Some(match self.vvc_sei.get(&unit)? {
            VvcSeiContext::Timing(layout) => VvcNalContext::Timing(layout),
            VvcSeiContext::FaceVideo(layout) => VvcNalContext::FaceVideo(layout),
        })
    }

    // Bind only the input NALs. OLS extraction may rewrite scalable nesting
    // and move the payload within the RBSP, even if its value is unchanged.
    pub(crate) fn bind_vvc_sei<'a>(
        &mut self,
        units: impl Iterator<Item = SubUnitId>,
        timing: impl Fn(usize) -> Option<&'a VvcTimingContext>,
        face: impl Fn(usize) -> Option<&'a VvcFaceVideoContext>,
    ) {
        self.vvc_sei.extend(units.enumerate().filter_map(|(i, id)| {
            let layout = timing(i)
                .cloned()
                .map(VvcSeiContext::Timing)
                .or_else(|| face(i).cloned().map(VvcSeiContext::FaceVideo))?;
            Some((id, layout))
        }));
    }

    pub(crate) fn vvc_discarded(&self, unit: SubUnitId) -> bool {
        self.vvc_discarded.contains(&unit) || self.vvc_projection(unit) == VvcProjection::Excluded
    }

    pub(crate) fn vvc_missing_zero(&self, frame: FrameId) -> bool {
        self.vvc_missing_zero.contains(&frame)
    }

    /// State immediately before parsing the frame at this physical OBU.
    pub fn av2_snapshot(&self, first_coded: SubUnitId) -> Option<&Av2ReferenceSnapshot> {
        self.av2_snapshots.get(&first_coded)
    }

    /// Source OBUs selected by the actual reference slot transition.
    pub fn av2_sources(&self, first_coded: SubUnitId) -> Option<&Av2FrameSources<SubUnitId>> {
        self.av2_sources.get(&first_coded)
    }

    /// Declarations selected by this physical frame instruction, including
    /// a show-existing instruction with its own output metadata.
    pub fn av2_metadata(&self, first_coded: SubUnitId) -> Option<&Av2FrameMetadata> {
        self.av2_metadata.get(&first_coded).map(Arc::as_ref)
    }

    pub fn frames(&self) -> &SnapshotVec<FrameAssembly> {
        &self.frames
    }

    /// The first known reconstruction limit or unsupported feature on the
    /// selected VVC picture's dependency path. Syntax remains available.
    pub fn vvc_preflight_error(
        &self,
        frame: FrameId,
    ) -> Option<(FrameId, codec_vvc::decode::DecodeError)> {
        self.vvc_references.preflight_error(frame)
    }

    /// Entries with RprConstraintsActiveFlag in the two RPLs of this VCL
    /// NAL. A PH or a slice with only ordinary references has no entries.
    pub fn vvc_resampled_references(&self, slice: SubUnitId) -> &[VvcResampledReference] {
        self.vvc_references
            .resampling
            .get(&slice)
            .map_or(&[], AsRef::as_ref)
    }

    /// The configuration supplied before this picture, when the physical
    /// units alone cannot recover it. Never look ahead to a later declaration.
    pub fn external_vvc_config(&self, frame: &FrameAssembly) -> Option<&VvcConfig> {
        let FrameSyntax::Vvc {
            declaration: Some(id),
            parameters: None,
            ..
        } = frame.syntax
        else {
            return None;
        };
        self.external_vvc.get(&id)
    }

    /// Parameter slots selected at the first VCL of this picture, in the
    /// same order as a VvcConfig. No future suffix or inactive PPS is used.
    pub fn vvc_active_parameters<'a>(
        &'a self,
        frame: &'a FrameAssembly,
    ) -> impl Iterator<Item = VvcRestartParameter<'a>> {
        let (physical, mixed) = match &frame.syntax {
            FrameSyntax::Vvc {
                parameters: Some(ids),
                ..
            } => (ids.as_ref(), None),
            FrameSyntax::Vvc {
                declaration: Some(_),
                ..
            } => (
                &[][..],
                self.declared_vvc_slots
                    .get(&SubUnitId(frame.coded.start as u32)),
            ),
            _ => (&[][..], None),
        };
        physical
            .iter()
            .copied()
            .map(VvcRestartParameter::Unit)
            .chain(self.vvc_parameters_from_slots(mixed))
    }

    fn vvc_parameters_from_slots<'a>(
        &'a self,
        slots: Option<&'a VvcSlots>,
    ) -> impl Iterator<Item = VvcRestartParameter<'a>> {
        slots
            .into_iter()
            .flat_map(|slots| slots.iter())
            .map(move |(key, source)| match *source {
                VvcOrigin::Unit(id) => VvcRestartParameter::Unit(id),
                VvcOrigin::Declared(record) => {
                    let nal = vvc_sets(&self.external_vvc[&record])
                        .find(|nal| VvcParameter::key(nal).as_ref() == Some(key))
                        .expect("slot from the indexed declaration");
                    VvcRestartParameter::Declared { record, nal }
                }
            })
    }

    /// H.266 §§7.4.3.3–6. A CLVSS can be followed by a picture that activates
    /// a previously unused PPS. Restore the surviving slots once, leaving
    /// the first AU's own in-band prefix and suffix in their original positions.
    pub fn vvc_restart_parameters(
        &self,
        frame: &FrameAssembly,
    ) -> impl Iterator<Item = VvcRestartParameter<'_>> {
        let first = frame.group.start;
        self.vvc_parameters_from_slots(self.vvc_restarts.get(&frame.record))
            .filter(move |slot| match slot {
                VvcRestartParameter::Unit(id) => (id.0 as usize) < first,
                VvcRestartParameter::Declared { .. } => true,
            })
    }

    /// The leading PU of a replayable layered CVSS. Read its own physical
    /// VPS and reuse the original §C.6 survey, even after a VPS ID is reused.
    pub fn vvc_layered_restart(
        &self,
        start: FrameId,
    ) -> Option<(SubUnitId, codec_vvc::access::VvcLayerSurvey)> {
        let survey = self.vvc_layered.get(&start)?;
        let FrameSyntax::Vvc {
            parameters: Some(sets),
            ..
        } = &self.for_record(start).next()?.syntax
        else {
            return None;
        };
        // The selected VPS is always present and first for a layered OLS.
        Some((*sets.first()?, **survey))
    }

    /// Every frame in the AU/TU containing this physical NAL or OBU.
    /// Original units consumed by the replay step covering this input,
    /// including waiting extended layers that produced no frame of their own.
    pub fn replay_units(&self, id: SubUnitId) -> Option<Range<usize>> {
        let i = id.0 as usize;
        let next = self.frames.partition_point(|f| f.group.end <= i);
        let span = self.frames.get(next)?.replay_units();
        span.contains(&i).then_some(span)
    }

    pub fn for_unit(&self, id: SubUnitId) -> impl Iterator<Item = &FrameAssembly> {
        let i = id.0 as usize;
        let start = self.frames.partition_point(|f| f.group.end <= i);
        self.frames
            .range(start..)
            .take_while(move |f| f.group.start <= i)
    }

    pub fn for_record(&self, id: FrameId) -> impl Iterator<Item = &FrameAssembly> {
        let start = self.frames.partition_point(|f| f.record < id);
        self.frames
            .range(start..)
            .take_while(move |f| f.record == id)
    }

    /// One sample can contain several coded pictures and explicit outputs.
    pub fn for_action(
        &self,
        action: &analyzer_core::presentation::DecodeAction,
    ) -> Option<&FrameAssembly> {
        let first = action.units.first()?.0 as usize;
        self.for_record(action.record)
            .find(|f| f.coded.contains(&first))
    }

    /// Match the picture header and all slices against the actual NALs.
    /// Transport framing can retain additional AUDs and parameter sets,
    /// and an individual NAL may occupy several disjoint packet fragments.
    pub(crate) fn attach_vvc<T>(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        group: Range<usize>,
        au: &VvcAccessUnit<T>,
        origin: impl Fn(usize) -> SubUnitId,
    ) -> Option<()> {
        let discarded = self.validate_vvc_group(units, &group, au.units(), &origin)?;
        let (record, coded) = Self::vvc_picture_bounds(units, au.units(), origin)?;
        if self.frames.last().is_some_and(|f| f.record > record) {
            return None;
        }
        self.vvc_discarded.extend(discarded);
        let ph = au.picture_header();
        self.frames.push(FrameAssembly {
            record,
            group,
            coded,
            display_size: Some((au.config().width(), au.config().height())),
            // Resolved together with the picture's reference history below.
            reconstruction_supported: false,
            syntax: FrameSyntax::Vvc {
                access: au.random_access(),
                operating_point: au.operating_point(),
                layer: PictureLayer {
                    temporal: au.temporal_id(),
                    spatial: au.layer_id().get(),
                    extended: None,
                },
                poc_lsb: ph.ph_pic_order_cnt_lsb,
                poc: None,
                output_flag: ph.ph_pic_output_flag,
                output: if ph.ph_pic_output_flag == Some(false) {
                    PictureOutput::Hidden
                } else {
                    PictureOutput::Unknown
                },
                parameters: None,
                declaration: None,
                metadata: None,
            },
        });
        Some(())
    }

    fn validate_vvc_group<T>(
        &self,
        units: &SnapshotVec<SubUnit>,
        group: &Range<usize>,
        nals: &[(VvcNalUnit, T)],
        origin: impl Fn(usize) -> SubUnitId,
    ) -> Option<Vec<SubUnitId>> {
        if group.is_empty()
            || group.end > units.len()
            || self
                .frames
                .last()
                .is_some_and(|f| f.group.end > group.start)
        {
            return None;
        }
        let mut expected = nals
            .iter()
            .enumerate()
            .map(|(i, (nal, _))| (origin(i), nal.header().nal_unit_type))
            .peekable();
        let mut discarded = Vec::new();
        for unit in units.range(group.clone()) {
            let SubUnitKind::Tagged {
                schema: crate::units::VVC_NALU,
                code,
            } = unit.kind
            else {
                return None;
            };
            let ty = VvcNaluType::try_from(code).ok()?;
            // Only the assembler's source tags can disambiguate a discarded
            // NAL whose type code alone looks like a real PH or slice.
            let Some((_, actual)) = expected.next_if(|(id, _)| *id == unit.id) else {
                if (ty.is_vcl() || ty == VvcNaluType::PhNut)
                    && self.vvc_projection(unit.id) != VvcProjection::Excluded
                {
                    discarded.push(unit.id);
                }
                continue;
            };
            if actual != ty {
                return None;
            }
        }
        expected.next().is_none().then_some(discarded)
    }

    fn vvc_picture_bounds<T>(
        units: &SnapshotVec<SubUnit>,
        nals: &[(VvcNalUnit, T)],
        origin: impl Fn(usize) -> SubUnitId,
    ) -> Option<(FrameId, Range<usize>)> {
        let mut record = None;
        let mut header = None;
        let mut end = None;
        for (i, (nal, _)) in nals.iter().enumerate() {
            let ty = nal.header().nal_unit_type;
            if ty.is_vcl() || ty == VvcNaluType::PhNut {
                let index = origin(i).0 as usize;
                header.get_or_insert(index);
                if ty.is_vcl() {
                    record.get_or_insert(units.get(index)?.frame_id);
                    end = Some(index + 1);
                }
            }
        }
        Some((record?, header?..end?))
    }

    /// Call immediately after attaching a VVC AU. The transport owns the
    /// mapping from each assembler input index to its physical NAL and the
    /// lifetime of the parameter origins for this track and discontinuity.
    pub(crate) fn bind_vvc_origins<T>(
        &mut self,
        origins: &mut VvcOrigins,
        au: &VvcAccessUnit<T>,
        origin: impl Fn(usize) -> SubUnitId,
    ) -> VvcIssues {
        let Some(FrameAssembly {
            record,
            group,
            coded,
            syntax:
                FrameSyntax::Vvc {
                    parameters,
                    declaration,
                    metadata,
                    ..
                },
            ..
        }) = self.frames.last_mut()
        else {
            return VvcIssues::default();
        };
        origins.check_continuity(au);
        origins.position = Some(au.position());
        let slice = au
            .units()
            .iter()
            .position(|(n, _)| n.header().nal_unit_type.is_vcl())
            .expect("assembled picture has a slice");
        let period = au
            .buffering_period_issue()
            .and_then(|(nal, offset, issue)| {
                Some((origins.sei.origin(origin(nal), offset)?, issue))
            });
        let (physical, local, selected) = origins.sei.bind(au, slice, &origin);
        *metadata = physical;
        let (prefix, rest) = au.units().split_at(slice);
        origins.observe(prefix, &origin);
        *parameters = origins.selected(au.config());
        if parameters.is_none()
            && let Some((id, config)) = &origins.declared
            && *id < *record
        {
            *declaration = Some(*id);
            self.external_vvc.entry(*id).or_insert_with(|| {
                // Retain the original declaration for each missing slot.
                // Re-announcing an active snapshot must not overwrite a
                // physical origin or an earlier SDP declaration.
                // §7.4.3.6. A suffix is available only after its original
                // AU. A negotiated snapshot cannot replace that delivery.
                for key in vvc_sets(config)
                    .filter(|nal| nal.header().nal_unit_type != VvcNaluType::SuffixApsNut)
                    .filter_map(VvcParameter::key)
                {
                    origins
                        .positions
                        .entry(key)
                        .or_insert(VvcOrigin::Declared(*id));
                }
                config.clone()
            });
            if let Some(active) = origins.selected_slots(au.config()) {
                self.declared_vvc_slots
                    .insert(SubUnitId(coded.start as u32), active);
            }
        }
        origins.attach_vui(au.config(), metadata);
        let id = VvcPictureId {
            frame: *record,
            unit: SubUnitId(coded.start as u32),
            field: au.field_info().map(|(nal, _)| origin(nal)),
            local,
        };
        // A valid SDP base alone cannot recover an APS delivered outside
        // the recording. Require a complete binding at the first VCL.
        let has_parameters = parameters.is_some() || self.declared_vvc_slots.contains_key(&id.unit);
        let group_start = group.start;
        let index = self.frames.len() - 1;
        let batch = origins.references.observe(
            &mut self.vvc_references,
            au,
            id,
            has_parameters,
            &origin,
            |source| vvc_metadata::history::message_source(&self.frames, source),
        );
        let start = self.vvc_references.replay_start(id.frame);
        if start == Some(id.frame)
            && origins.positions.values().any(|origin| match origin {
                VvcOrigin::Unit(id) => (id.0 as usize) < group_start,
                VvcOrigin::Declared(_) => true,
            })
        {
            self.vvc_restarts
                .insert(id.frame, origins.positions.clone());
        }
        // A suffix APS can only supply a later picture.
        origins.observe(rest, |index| origin(slice + index));
        if let Ok(batch) = &batch {
            self.frames[index].reconstruction_supported =
                start.is_some() && batch.output != VvcPictureOutput::Hidden;
        }
        origins
            .sequence
            .attach(au.layer_id(), &mut self.frames, index, selected);
        let failure = match batch {
            Ok(batch) => {
                self.apply_vvc_output(index, batch);
                None
            }
            Err(error) => Some(error),
        };
        VvcIssues { period, failure }
    }

    /// Publish only after attaching every projected PU and its physical
    /// parameter origins. A hidden reference can be a replay anchor without
    /// itself being eligible for display.
    fn bind_vvc_layered_output(
        &mut self,
        tracker: &mut VvcLayeredReferenceTracker,
        frames: Range<usize>,
        au: &codec_vvc::access::VvcLayeredAccessUnit<SubUnitId>,
        pending: &mut vvc_metadata::Projected,
    ) -> Result<Option<codec_vvc::decode::DecodeError>, VvcOrderFailure> {
        let origin = |(i, offset): (usize, u32)| pending.origin(au.units()[i].1, offset);
        let ids = self
            .frames
            .range(frames.clone())
            .zip(au.pictures())
            .map(|(frame, pu)| VvcPictureId {
                frame: frame.record,
                unit: SubUnitId(frame.coded.start as u32),
                field: pu.field_info().map(|(nal, _)| au.units()[nal].1),
                local: VvcAnnotationSources {
                    picture_timing: None,
                    mask: pu.object_mask_source().and_then(origin),
                    regions: pu.annotated_regions_source().and_then(origin),
                    film_grain: pu.film_grain_update().and_then(origin),
                    alpha_channel: pu.alpha_channel_update().and_then(origin),
                    frame_packing: pu.frame_packing_update().and_then(origin),
                    omnidirectional: pu.omnidirectional().filter_map(origin),
                    orientation: pu.display_orientation_update().and_then(origin),
                    aspect_ratio: pu.sample_aspect_ratio_update().and_then(origin),
                    content_colour_volume: pu.content_colour_volume_update().and_then(origin),
                    source_picture_timing: pu.source_picture_timing_update().and_then(origin),
                    phase_indication: pu.phase_indication_update().and_then(origin),
                    modality: pu.modality_update().and_then(origin),
                    image_format: pu.image_format_update().and_then(origin),
                    ai_usage: pu.ai_usage_update().and_then(origin),
                    packed_regions: pu.packed_regions_update().and_then(origin),
                    packed_regions_carrier: pu.packed_regions_carrier().and_then(origin),
                    encoder_optimization: pu.encoder_optimization_update().and_then(origin),
                },
            })
            .collect::<Vec<_>>();
        if let Some((_, last)) = au.units().last() {
            pending.retire(*last);
        }
        let observation = tracker.observe(&mut self.vvc_references, au, &ids, |source| {
            vvc_metadata::history::message_source(&self.frames, source)
        })?;
        for (index, result) in frames.zip(observation.batches) {
            self.frames[index].reconstruction_supported =
                self.vvc_references.replay_start(result.id.frame).is_some()
                    && result.batch.output != VvcPictureOutput::Hidden;
            self.apply_vvc_output(index, result.batch);
        }
        Ok(observation.decode_error)
    }

    // A bump may refer to a different AU or a different PU in the same
    // record. Never attach persistent state to the picture triggering it.
    fn vvc_output_metadata(&mut self, id: VvcPictureId) -> &mut VvcPictureMetadata {
        self.vvc_metadata_at(self.vvc_frame_index(id))
    }

    fn vvc_frame_index(&self, id: VvcPictureId) -> usize {
        let first = self.frames.partition_point(|f| f.record < id.frame);
        let offset = self
            .frames
            .range(first..)
            .take_while(|f| f.record == id.frame)
            .position(|f| f.coded.start == id.unit.0 as usize)
            .expect("released VVC picture belongs to this index");
        first + offset
    }

    fn vvc_metadata_at(&mut self, frame: usize) -> &mut VvcPictureMetadata {
        let FrameSyntax::Vvc { metadata, .. } = &mut self.frames[frame].syntax else {
            unreachable!("attached VVC picture")
        };
        Arc::make_mut(metadata.get_or_insert_with(Default::default))
    }

    pub(crate) fn take_vvc_colour_change(&mut self) -> Option<FrameId> {
        self.first_vvc_colour_change.take()
    }

    fn update_vvc_modality(
        &mut self,
        id: VvcPictureId,
        update: impl FnOnce(&mut VvcPictureMetadata),
    ) {
        let metadata = self.vvc_output_metadata(id);
        let previous = metadata.permits_vui_colour();
        update(metadata);
        if previous != metadata.permits_vui_colour() {
            self.first_vvc_colour_change = Some(
                self.first_vvc_colour_change
                    .map_or(id.frame, |f| f.min(id.frame)),
            );
        }
    }

    fn apply_vvc_output(
        &mut self,
        index: usize,
        batch: codec_vvc::output::VvcOutputBatch<VvcPictureId>,
    ) {
        for event in batch.film_grain {
            self.vvc_output_metadata(event.id).film_grain = Some(VvcPresentation {
                source: event.source.id.local.film_grain,
                state: event.state,
            });
        }
        for event in batch.alpha_channel {
            self.vvc_output_metadata(event.id).alpha_channel = Some(VvcPresentation {
                source: event.source.id.local.alpha_channel,
                state: event.state,
            });
        }
        for event in batch.source_picture_timing {
            self.vvc_output_metadata(event.id).source_picture_timing =
                Some(Box::new(VvcPresentation {
                    source: event.source.id.local.source_picture_timing,
                    state: event.state,
                }));
        }
        for event in batch.content_colour_volume {
            self.vvc_output_metadata(event.id).content_colour_volume =
                Some(Box::new(VvcPresentation {
                    source: event.source.id.local.content_colour_volume,
                    state: event.state,
                }));
        }
        for event in batch.frame_packing {
            self.vvc_output_metadata(event.id).frame_packing = Some(Box::new(VvcPacking {
                presentation: VvcPresentation {
                    source: event.source.id.local.frame_packing,
                    state: event.state,
                },
                constituent: event.constituent,
                paired_with_previous: event.paired_with_previous.map(|mate| mate.unit),
            }));
        }
        for event in batch.colour_transforms {
            let declarations = self
                .vvc_output_metadata(event.declaration_id)
                .transforms
                .as_mut()
                .expect("selected transforms bound before output");
            let group = declarations.release(&event);
            self.vvc_output_metadata(event.id)
                .transforms
                .get_or_insert_with(Default::default)
                .released = group;
        }
        for view in batch.text_descriptions {
            self.release_text(view);
        }
        for view in batch.neural_filters {
            self.release_neural(view);
        }
        self.release_faces(&batch.face_video);
        for change in batch.vui_colour_changes {
            self.update_vvc_modality(change.id, |m| m.pending_ignore_vui_colour = change.ignore);
        }
        for event in batch.modality {
            self.update_vvc_modality(event.id, |metadata| {
                metadata.modality = Some(VvcPresentation {
                    source: event.source.id.local.modality,
                    state: event.state,
                });
                if let Some(status) = &mut metadata.volume_status {
                    *status = event.state.colour_volume_status(*status);
                }
            });
        }
        for event in batch.image_format_metadata {
            self.vvc_output_metadata(event.id).image_format = Some(VvcPresentation {
                source: event.source.id.local.image_format,
                state: event.state,
            });
        }
        for event in batch.ai_usage_restrictions {
            self.vvc_output_metadata(event.id).ai_usage = Some(VvcPresentation {
                source: event.source.id.local.ai_usage,
                state: event.state,
            });
        }
        for event in batch.packed_regions {
            self.vvc_output_metadata(event.id).packed_regions = Some(VvcPresentation {
                source: event.source.id.local.packed_regions,
                state: event.state,
            });
        }
        for event in batch.phase_indication {
            self.vvc_output_metadata(event.id).phase_indication = Some(VvcPresentation {
                source: event.source.id.local.phase_indication,
                state: event.state,
            });
        }
        for event in batch.encoder_optimization {
            self.vvc_output_metadata(event.id).encoder_optimization =
                Some(Box::new(VvcOptimization {
                    presentation: VvcPresentation {
                        source: event.source.id.local.encoder_optimization,
                        state: event.state,
                    },
                    pic_quant: event.pic_quant,
                    source_picture_indicated: event.source_picture_indicated,
                }));
        }
        for event in batch.omnidirectional {
            let id = event.id;
            self.vvc_output_metadata(id).omnidirectional =
                Some(Box::new(VvcOmnidirectionalPresentation::bind(event)));
        }
        for event in batch.display_orientation {
            self.vvc_output_metadata(event.id).orientation = Some(VvcPresentation {
                source: event.source.id.local.orientation,
                state: event.state,
            });
        }
        for event in batch.sample_aspect_ratio {
            self.vvc_output_metadata(event.id).aspect_ratio = Some(VvcPresentation {
                source: event.source.id.local.aspect_ratio,
                state: event.state,
            });
        }
        for event in batch.alpha_samples {
            use codec_vvc::output::VvcAlphaSampleEvent;
            match event {
                VvcAlphaSampleEvent::Activated(samples) => {
                    self.vvc_output_metadata(samples.id).alpha_samples =
                        Some(Box::new(VvcAlphaLifetime { samples, end: None }));
                }
                VvcAlphaSampleEvent::Ended { samples, reason } => {
                    let active = self
                        .vvc_output_metadata(samples.id)
                        .alpha_samples
                        .as_mut()
                        .expect("alpha samples activated before end");
                    debug_assert_eq!(active.samples, samples);
                    debug_assert!(active.end.is_none());
                    active.end = Some(reason);
                }
            }
        }
        for event in batch.object_masks {
            let metadata = self.vvc_output_metadata(event.id);
            metadata.object_masks = Some(Box::new(event));
        }
        for event in batch.annotated_regions {
            let metadata = self.vvc_output_metadata(event.id);
            metadata.annotated_regions = Some(Box::new(event));
        }
        let frame = &mut self.frames[index];
        let FrameSyntax::Vvc { poc, output, .. } = &mut frame.syntax else {
            unreachable!("attached VVC picture")
        };
        *poc = Some(batch.poc);
        *output = match batch.output {
            VvcPictureOutput::Immediate => PictureOutput::Immediate,
            VvcPictureOutput::Implicit => PictureOutput::Implicit,
            VvcPictureOutput::Hidden => PictureOutput::Hidden,
        };
        if !batch.before.is_empty() || !batch.after.is_empty() {
            self.implicit.insert(
                SubUnitId(frame.coded.start as u32),
                ImplicitOutputs {
                    before: batch.before.into_iter().map(|p| p.unit).collect(),
                    after: batch.after.into_iter().map(|p| p.unit).collect(),
                },
            );
        }
    }

    /// Attach a codec-validated TU in record order. Container readers can
    /// supply externally delimited samples and configuration OBUs in a
    /// different part of the file. No synthetic delimiter or clock is added.
    /// Missing or inconsistent physical origins reject the entire attachment.
    pub(super) fn attach_av2(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        first: SubUnitId,
        input: Av2Group<'_>,
        history: &mut Av2History,
        replaced: Option<Av2OutputOrder<SubUnitId>>,
        origin: impl Fn(usize) -> Option<SubUnitId>,
    ) -> Option<Range<usize>> {
        let tu = input.unit()?;
        let start = first.0 as usize;
        if self.av2_complete_stream()
            && (!history.accepts_complete(tu)
                || replaced
                    .as_ref()
                    .is_some_and(|old| !old.accepts_reconfiguration(tu)))
        {
            return None;
        }
        let group = start..start.checked_add(input.full.obus().len())?;
        if group.end > units.len()
            || self.frames.last().is_some_and(|f| f.group.end > start)
            || !units
                .range(group.clone())
                .zip(input.full.obus())
                .all(|(unit, obu)| {
                    unit.byte_range == obu.range()
                        && unit.kind == av2_kind(obu.obu.header().obu_type)
                })
        {
            return None;
        }
        let parameter = |offset: usize, obu: &Av2Obu| {
            let id = origin(offset)?;
            let source = units.get(id.0 as usize)?;
            (source.byte_range == (offset..offset.checked_add(obu.encoded_len())?)
                && source.kind == av2_kind(obu.header().obu_type))
            .then_some(id)
        };
        let recording_start = history.recording_start.take();
        let previous = history
            .last
            .as_ref()
            .and_then(|(position, id)| tu.follows(position).then_some(*id));
        let branch = if input.selected.is_none()
            && recording_start.is_none_or(|id| id == first)
            && !tu.frames().is_empty()
        {
            history.branch(tu, units[start + input.coded(0)?.start].id)
        } else {
            None
        };
        let reconstruction =
            codec_av2::decode::ReconstructionHistory::advance(history.reconstruction.as_ref(), tu)
                .ok();
        let begin = self.frames.len();
        let mut bindings = Vec::new();
        let mut metadata = Vec::new();
        for (i, frame) in tu.frames().iter().enumerate() {
            let range = input.coded(i)?;
            let coded = start + range.start..start + range.end;
            let record = units[coded.start].frame_id;
            let config = frame.config();
            let Some(sequence) = parameter(config.sequence_offset(), config.sequence()) else {
                self.frames.split_off(begin);
                return None;
            };
            let multi_frame = config
                .multi_frame_offset()
                .zip(config.multi_frame())
                .and_then(|(offset, obu)| parameter(offset, obu));
            let content = config
                .content_offset()
                .zip(config.content_obu())
                .and_then(|(offset, obu)| parameter(offset, obu));
            let film_grain = frame
                .film_grain_offset()
                .zip(frame.film_grain_obu())
                .and_then(|(offset, obu)| {
                    Some(Av2GrainSource {
                        obu: parameter(offset, obu)?,
                        slot: frame.info().fgm_id?,
                        seed: frame.info().grain_seed?,
                    })
                });
            let points = tu
                .operating_point_colors()
                .iter()
                .filter(|binding| binding.applies_to(frame.header()));
            let mut selected = Vec::new();
            let resolved = (|| {
                let mut bind = |offset: usize, obu: &Av2Obu| {
                    selected.push(parameter(offset, obu)?);
                    Some(())
                };
                for level in frame.quantization_matrix_levels() {
                    if let Some(qm) = frame.quantization_matrix_obu(level) {
                        bind(frame.quantization_matrix_offset(level)?, qm)?;
                    }
                }
                if let Some(layers) = frame.layer_selection() {
                    for source in [
                        layers.msdo(),
                        layers.global(),
                        layers.global_atlas(),
                        layers.local(),
                        layers.local_atlas(),
                    ]
                    .into_iter()
                    .flatten()
                    {
                        bind(source.offset(), source.obu())?;
                    }
                }
                let timing_sets = frame
                    .removal_timings()
                    .iter()
                    .filter_map(|t| t.operating_points);
                let color_sets = points.map(|binding| binding.source.set);
                let requested = input.selected.map(|choice| choice.source.set);
                for set in requested.into_iter().chain(timing_sets).chain(color_sets) {
                    let id = origin(set.offset)?;
                    let unit = units.get(id.0 as usize)?;
                    if unit.byte_range.start != set.offset
                        || unit.kind != av2_kind(Av2ObuType::OperatingPointSet)
                    {
                        return None;
                    }
                    selected.push(id);
                }
                if !frame.metadata().is_empty() || !frame.metadata_updates().is_empty() {
                    let bound = Av2FrameMetadata::bind(frame, |offset, obu| {
                        let id = parameter(offset, obu)?;
                        selected.push(id);
                        Some(id)
                    })?;
                    metadata.push((units[coded.start].id, Arc::new(bound)));
                }
                Some(())
            })();
            if multi_frame.is_some() != config.multi_frame().is_some()
                || content.is_some() != config.content_obu().is_some()
                || !frame.is_discarded() && film_grain.is_some() != frame.info().fgm_id.is_some()
                || resolved.is_none()
                || self.frames.last().is_some_and(|f| f.record > record)
            {
                self.frames.split_off(begin);
                return None;
            }
            if !selected.is_empty() {
                selected.sort_unstable_by_key(|id| id.0);
                selected.dedup();
                bindings.push((units[coded.start].id, selected.into_boxed_slice()));
            }
            self.frames.push(FrameAssembly {
                record,
                group: group.clone(),
                coded,
                display_size: frame.display_size(),
                reconstruction_supported: reconstruction.is_some() && !frame.is_discarded(),
                syntax: FrameSyntax::Av2 {
                    access: tu.random_access(),
                    recording_start,
                    step: if frame.is_discarded() {
                        Av2DecodeStep::DiscardLeading
                    } else if self.frames.len() == begin {
                        tu.decode_step()
                    } else {
                        Av2DecodeStep::Continue
                    },
                    previous,
                    branch: branch.map(|(_, link, _)| link),
                    header: frame.header(),
                    chroma_format: config.syntax().prefix.chroma_format_idc,
                    auxiliary_plane: av2_auxiliary_plane(frame),
                    output: frame.output(),
                    order_hint: frame.info().order_hint.or(frame.info().sef_order_hint),
                    existing_slot: frame.info().frame_to_show_map_idx,
                    film_grain,
                    sequence,
                    multi_frame,
                    content,
                    color: av2_frame_color(frame, tu),
                },
            });
        }
        // Commit references and output only after the entire TU has physical origins.
        self.av2_parameters.extend(bindings);
        self.av2_metadata.extend(metadata);
        if previous.is_none() {
            history.reset();
        } else if tu.ends_previous_multistream() {
            // Output order still needs the pending pictures from the old CMVS.
            history.sources.clear();
        } else if tu.initial_stream_assignment().is_some() {
            for (x, sources) in std::mem::take(&mut history.sources) {
                if let Some(stream) = tu.successor_stream_id(x) {
                    history.sources.insert(stream, sources);
                }
            }
        }
        if let Some((x, mut link, shared_points)) = branch {
            link.previous = Some(units[self.frames[begin].coded.start].id);
            if shared_points {
                for peer in history.branches.values_mut() {
                    peer.shared_points = true;
                }
            }
            history.branches.insert(x, link);
        } else {
            history.branches.clear();
        }
        history.reconstruction = reconstruction;
        let mut layers = 0u32;
        for (i, frame) in tu.frames().iter().enumerate() {
            let producer = units[self.frames[begin + i].coded.start].id;
            if i == 0 {
                history.last = Some((tu.position(), producer));
            }
            let stream = frame.stream_id();
            let state = history.sources.entry(stream).or_default();
            self.av2_snapshots
                .insert(producer, state.snapshot_for(frame));
            let mask = 1u32 << stream;
            let sources = state.observe(frame, layers & mask == 0, producer);
            if self.av2_complete_stream() && !frame.is_discarded() {
                let resolved = match &sources {
                    Some(Av2FrameSources::ShowExisting(_)) => {
                        frame.output() == Av2Output::ShowExisting
                    }
                    Some(Av2FrameSources::References(refs)) => {
                        frame.output() != Av2Output::ShowExisting
                            && refs.iter().all(Option::is_some)
                    }
                    None => false,
                };
                if !resolved
                    || frame.info().missing_reference_history()
                    || frame.info().display_order_hint().is_none()
                    || frame.info().refresh_mask().is_none()
                {
                    return None;
                }
                history.last_instruction = Some((self.frames[begin + i].record, producer));
            }
            if let Some(sources) = sources {
                self.av2_sources.insert(producer, sources);
            }
            layers |= mask;
        }
        let producer = |i: usize| units[self.frames[begin + i].coded.start].id;
        // A continuous description change carries only display obligations.
        // References, reconstruction and parameters belong to the new entry.
        let releases = if let Some(old) = replaced {
            history.order = old;
            history.order.observe_reconfigured_unit(tu, producer)
        } else {
            history.order.observe_unit(tu, producer)
        };
        if self.av2_complete_stream()
            && releases.is_none()
            && tu.decode_step() != Av2DecodeStep::DiscardLeading
        {
            return None;
        }
        if let Some(releases) = releases {
            for (i, outputs) in releases.into_iter().enumerate() {
                if !outputs.before.is_empty() || !outputs.after.is_empty() {
                    self.implicit.insert(
                        producer(i),
                        ImplicitOutputs {
                            before: outputs.before,
                            after: outputs.after,
                        },
                    );
                }
            }
        }
        Some(begin..self.frames.len())
    }

    /// Bind a matching sample-entry plane to a just-attached AV2 instruction.
    /// The LCR remains authoritative if there was no direct declaration.
    pub(super) fn bind_av2_plane(&mut self, index: usize, plane: AuxiliaryPlane) {
        let FrameSyntax::Av2 {
            auxiliary_plane, ..
        } = &mut self.frames[index].syntax
        else {
            unreachable!("index returned by attach_av2")
        };
        *auxiliary_plane = Some(if auxiliary_plane.is_some_and(|role| role != plane) {
            AuxiliaryPlane::Conflicting
        } else {
            plane
        });
    }

    pub(crate) fn project(
        &self,
        record: RecordContext<'_>,
        graph: &mut PresentationIndex,
    ) -> AnalyzerResult<()> {
        let frame = record.frame;
        if self.excluded_av2_sample(record.format, frame) {
            graph.set_restart(frame.id, crate::presentation::Restart::Unknown);
            graph.no_display(frame.id);
            return Ok(());
        }
        if self.frames.is_empty()
            || (frame.codec != codecs::VVC && frame.codec != codecs::AV2)
            || frame.is_corrupted
            || matches!(record.projected, Some(Err(_)))
        {
            return Ok(());
        }
        let mut all_hidden = None;
        for assembled in self.for_record(frame.id) {
            let trigger = record.units[assembled.coded.start].id;
            let (layer, config, output, slot) = match assembled.syntax {
                FrameSyntax::Vvc {
                    layer,
                    output,
                    ref parameters,
                    declaration,
                    ..
                } => {
                    use crate::presentation::Restart;
                    let declared =
                        declaration.filter(|_| self.declared_vvc_slots.contains_key(&trigger));
                    // H.266 §8.1.1. A cold CRA or GDR can begin a replay
                    // without being an independently deliverable IDR. A
                    // structural IDR alone cannot prove a replay anchor.
                    if self.vvc_references.replay_start(frame.id) == Some(frame.id) {
                        graph.set_restart(frame.id, Restart::Candidate);
                    } else if frame.kind == FrameKind::VideoKey {
                        let restart = if parameters.is_none() && declared.is_none() {
                            Restart::MissingConfiguration
                        } else {
                            Restart::Unknown
                        };
                        graph.set_restart(frame.id, restart);
                    }
                    let config = if let Some(origins) = parameters {
                        Some(configuration(graph, record, origins.iter().copied()))
                    } else if let Some(source) = declared {
                        // The sample's actual declaration remains the base of
                        // a mixed SDP/in-band binding. Physical APS origins
                        // stay in vvc_active_parameters, never on the SDP row.
                        graph
                            .sample_for_record(frame.id)
                            .and_then(|sample| sample.configuration)
                            .filter(|&id| {
                                graph.configuration(id).is_some_and(|c| {
                                    c.record == source && c.track == frame.track_id
                                })
                            })
                    } else {
                        None
                    };
                    (layer, config, output, None)
                }
                FrameSyntax::Av2 {
                    step,
                    header,
                    sequence,
                    multi_frame,
                    content,
                    film_grain,
                    output,
                    existing_slot,
                    ..
                } => {
                    // An IVF tick belongs to its record, even when a TU spans
                    // multiple records or several TUs share that one tick.
                    if record.format == crate::formats::IVF {
                        graph.unbind_display_time(frame.id);
                    }
                    if step == Av2DecodeStep::DiscardLeading {
                        all_hidden.get_or_insert(true);
                        continue;
                    }
                    if assembled.open_start(frame, record.format == crate::formats::IVF) {
                        graph.set_restart(frame.id, crate::presentation::Restart::Candidate);
                    }
                    let origins = std::iter::once(sequence)
                        .chain(content)
                        .chain(multi_frame)
                        .chain(film_grain.map(|grain| grain.obu))
                        .chain(
                            self.av2_parameters
                                .get(&trigger)
                                .into_iter()
                                .flat_map(|ids| ids.iter().copied()),
                        );
                    let config = configuration(graph, record, origins);
                    let layer = PictureLayer {
                        temporal: header.tlayer_id(),
                        spatial: header.mlayer_id(),
                        extended: Some(header.xlayer_id()),
                    };
                    let output = match output {
                        Av2Output::Immediate => PictureOutput::Immediate,
                        Av2Output::Implicit => PictureOutput::Implicit,
                        Av2Output::NotOutput => PictureOutput::Hidden,
                        Av2Output::ShowExisting => PictureOutput::Unknown,
                    };
                    (layer, Some(config), output, existing_slot)
                }
            };
            // A pending texture still owns a presentation timestamp. Only
            // suppress this record if none of its instructions can present
            // an independent picture, irrespective of their order.
            let plane = match &assembled.syntax {
                FrameSyntax::Av2 {
                    auxiliary_plane, ..
                } => *auxiliary_plane,
                FrameSyntax::Vvc { metadata, .. } => metadata
                    .as_deref()
                    .and_then(VvcPictureMetadata::auxiliary_plane),
            };
            if let Some(plane) = plane {
                graph.mark_auxiliary(trigger, plane);
                all_hidden.get_or_insert(true);
            } else {
                *all_hidden.get_or_insert(true) &= output == PictureOutput::Hidden;
            }
            let units = record
                .units
                .range(assembled.coded.clone())
                .filter(|u| picture_input(u.kind) && !self.vvc_discarded(u.id))
                .map(|u| u.id)
                .collect();
            let (before, after) = self.implicit_outputs(trigger);
            if let Some(slot) = slot {
                let action = graph.push(
                    frame.id,
                    frame.track_id,
                    config,
                    ActionKind::ShowExisting { slot },
                    units,
                );
                let target = if let Some(Av2FrameSources::ShowExisting(source)) =
                    self.av2_sources(trigger)
                    && let Some(prior) = graph.action_for_unit(*source)
                    && prior.track == frame.track_id
                    && let ActionKind::Reconstruct(picture) = prior.kind
                {
                    Some(picture)
                } else {
                    None
                };
                graph.present_with_implicit_outputs(action, target, before, after);
                continue;
            }
            let action = graph.push(
                frame.id,
                frame.track_id,
                config,
                ActionKind::Unresolved(MissingDependency::MissingPayload),
                units,
            );
            graph.complete_with_implicit_outputs(action, Some(layer), output, before, after);
        }
        if let Some(batch) = self.av2_end.as_ref().and_then(|b| b.get(&frame.id)) {
            // The last physical frame can be a discarded leading peer
            // within this very record. Use the actual final instruction.
            let action = graph.action_for_unit(batch.anchor).map(|a| a.id);
            if !action.is_some_and(|id| graph.finish_implicit_outputs(id, &batch.pending)) {
                return Err(AnalyzerError::InvalidRange(
                    "Cannot resolve the final AV2 display batch".into(),
                ));
            }
        }
        // A tile or slice tail can be in a different physical record. Only
        // suppress that record if the entire record belongs to a known group
        // and at least one coded input continues an earlier picture.
        let continuation = || {
            let (Some(&first), Some(&last)) = (frame.sub_units.first(), frame.sub_units.last())
            else {
                return false;
            };
            self.for_unit(first)
                .next()
                .is_some_and(|f| f.group.contains(&(last.0 as usize)))
                && frame.sub_units.iter().any(|&u| {
                    graph.action_for_unit(u).is_some_and(|action| {
                        action.record < frame.id
                            && matches!(action.kind, ActionKind::Reconstruct(_))
                    })
                })
        };
        // An unassembled prefix or tail may have its own output. Its raw
        // units cannot inherit an adjacent picture's hidden state.
        let hidden_record = all_hidden == Some(true)
            && frame
                .sub_units
                .iter()
                .all(|&u| self.for_unit(u).next().is_some());
        if hidden_record || (all_hidden.is_none() && continuation()) {
            graph.no_display(frame.id);
        }
        Ok(())
    }
}

fn av2_kind(ty: Av2ObuType) -> SubUnitKind {
    SubUnitKind::Tagged {
        schema: crate::units::AV2_OBU,
        code: ty.as_u8(),
    }
}

fn picture_input(kind: SubUnitKind) -> bool {
    match kind {
        SubUnitKind::Tagged {
            schema: crate::units::VVC_NALU,
            code,
        } => VvcNaluType::try_from(code).is_ok_and(|ty| ty.is_vcl() || ty == VvcNaluType::PhNut),
        SubUnitKind::Tagged {
            schema: crate::units::AV2_OBU,
            code,
        } => Av2ObuType::try_from(code).is_ok_and(Av2ObuType::is_frame),
        _ => false,
    }
}

fn configuration(
    graph: &mut PresentationIndex,
    record: RecordContext<'_>,
    origins: impl Iterator<Item = SubUnitId> + Clone,
) -> ConfigurationId {
    let frame = record.frame;
    let active = graph
        .configurations()
        .iter()
        .rev()
        .find(|c| c.track == frame.track_id);
    if let Some(id) = active
        .filter(|active| active.units.iter().copied().eq(origins.clone()))
        .map(|active| active.id)
    {
        if graph.actions_for_record(frame.id).next().is_none() {
            graph.set_sample_configuration(frame.id, Some(id));
        }
        return id;
    }
    // Container generations belong to their description. Elementary
    // generations advance on this track only, independent of other tracks.
    let generation = record.description.map_or_else(
        || active.map_or(0, |c| c.generation + 1),
        |description| description.generation,
    );
    let id = graph.configure(|id| Configuration {
        id,
        track: frame.track_id,
        record: frame.id,
        cause: ConfigurationCause::InBand,
        description: record.description.map(|d| d.index),
        generation,
        previous: None,
        units: origins.clone().collect(),
    });
    let declared = origins
        .filter(|&u| graph.action_for_unit(u).is_none())
        .collect();
    graph.push(
        frame.id,
        frame.track_id,
        Some(id),
        ActionKind::Configure(id),
        declared,
    );
    id
}

pub(super) fn capabilities() -> Box<TrackCapabilities> {
    Box::new(TrackCapabilities {
        discovered: true,
        demux_supported: true,
        // Upgraded only when a complete coded picture has been established.
        indexed: false,
        syntax_inspectable: true,
        preview_compatible: false,
        reason: Some(TrackCapabilityReason::PreviewLimit(
            analyzer_core::model::PreviewLimit::new(
                analyzer_core::Key::literal("missing_random_access"),
                "No complete random access picture with its active configuration",
            ),
        )),
    })
}

pub(super) fn vvc(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    vvc_at(source, observer, None)
}

pub(crate) fn vvc_at(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
    requested: Option<crate::VvcOperatingPoint>,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("VVC"));
    }
    if !has_annexb_prefix(data) {
        return Err(AnalyzerError::MissingNalUnits { bytes: data.len() });
    }
    let mut stream = Stream::new(source, codecs::VVC, "VVC Annex-B", targets::ANNEX_B);
    stream
        .draft
        .container_configs
        .video_assembly
        .requested_vvc_operating_point = requested;
    let mut projection = vvc_projection::Projection::probe(source, observer, requested)?;
    let mut raw = RawVvc::default();
    for (mut packet, payload) in find_annexb_nalu_ranges(data) {
        // The splitter puts leading_zero_8bits before the first start code.
        // Retain them on that first packet so every byte remains addressable.
        if stream.draft.packets.is_empty() {
            packet.start = 0;
        }
        stream.record(packet, payload, observer)?;
        let draft = &mut stream.draft;
        if let Some(projection) = &mut projection {
            projection.record(draft)?;
            continue;
        }
        let frame = draft.frames.last().expect("indexed NAL record");
        if frame.is_corrupted || frame.sub_units.is_empty() {
            raw = RawVvc::default();
            continue;
        }
        let id = frame.sub_units[0];
        let packet = frame.byte_range.clone();
        let first = frame.index == 0;
        let short = frame.payload_range.start - frame.byte_range.start
            < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN;
        let bytes = source.slice_bytes(frame.payload_range.clone())?;
        let result = VvcNalUnit::decode_exact(bytes).and_then(|nal| {
            // A new PH can delimit a valid picture and then fail to select
            // its own PPS. Commit the prefix before resolving the new NAL.
            let boundary = raw.flush(draft, Some(&nal), id.0.checked_sub(1).map(SubUnitId));
            if short && nal.header().requires_zero_byte(first || boundary) {
                missing_vvc_zero(draft, id);
                raw = RawVvc::default();
                return Ok(None);
            }
            let record = VvcAnnexBUnit::from_record(&data[packet.clone()], packet.start, nal)?;
            raw.assembler.push_input(VvcHrdInput::AnnexB(record), id)
        });
        match result {
            Ok(Some(au)) => raw.commit(draft, au),
            Ok(None) => {}
            Err(error) => {
                raw = RawVvc::default();
                unresolved(draft, id, &error);
            }
        }
    }
    if let Some(projection) = projection {
        projection.finish(&mut stream.draft)?;
    } else {
        let last = stream.draft.sub_units.last().map(|u| u.id);
        raw.flush(&mut stream.draft, None, last);
    }
    finalize(&mut stream.draft);
    Ok(stream.draft)
}

/// §7.4.3.2 permits an OPI at a later CRA or GDR to supersede an inherited
/// restriction for the entire CVS. Keep only the first conflicting source.
#[derive(Default)]
struct VvcOpiSource(Option<SubUnitId>);

impl VvcOpiSource {
    fn observe(&mut self, source: Option<&SubUnitId>) {
        self.0 = source.map(|&id| self.0.unwrap_or(id));
    }

    fn confirm(
        &mut self,
        draft: &mut IngestDraft,
        error: codec_vvc::VvcCodecError,
    ) -> codec_vvc::VvcCodecResult<()> {
        let Some(at) = self.0.take() else {
            return Err(error);
        };
        unresolved(draft, at, &error);
        Ok(())
    }
}

#[derive(Default)]
struct RawVvc {
    assembler: VvcAccessUnitAssembler<SubUnitId>,
    origins: VvcOrigins,
    opi: VvcOpiSource,
}

impl RawVvc {
    fn commit(&mut self, draft: &mut IngestDraft, au: VvcAccessUnit<SubUnitId>) {
        let source = self.assembler.has_pending_opi_conflict().then(|| {
            &au.units()
                .iter()
                .find(|(n, _)| n.header().nal_unit_type.is_vcl())
                .expect("complete VVC AU")
                .1
        });
        self.opi.observe(source);
        commit_vvc(draft, au, &mut self.origins);
    }

    fn flush(
        &mut self,
        draft: &mut IngestDraft,
        next: Option<&VvcNalUnit>,
        last: Option<SubUnitId>,
    ) -> bool {
        let previous = |error| {
            self.opi.confirm(draft, error)?;
            // The assembler retained its validated parameter slots. Their
            // physical sources are unchanged, unlike replay and DPB state.
            self.origins.references = VvcReferenceTracker::default();
            Ok(())
        };
        let mut at = last;
        let source = |&id: &SubUnitId| at = Some(id);
        let mut terminal = None;
        let locate = |source: Option<&SubUnitId>| terminal = Some(source.copied());
        let result = match next {
            Some(nal) => self
                .assembler
                .finish_before_tracked(nal, source, previous, locate),
            None => self.assembler.finish_tracked(source, previous, locate),
        };
        match result {
            Ok(Some(au)) => {
                self.commit(draft, au);
                true
            }
            Ok(None) => false,
            Err(error) => {
                // A terminal OPI failure can belong to an earlier AU. All
                // other errors stay on this AU, never its next delimiter.
                if let Some(at) = terminal.and_then(|vcl| self.opi.0.or(vcl)).or(at) {
                    unresolved(draft, at, &error);
                }
                *self = Self::default();
                false
            }
        }
    }
}

pub(super) fn av2(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    av2_at(source, observer, crate::InputOptions::default())
}

pub(crate) fn av2_at(
    source: &ByteSource,
    observer: &mut dyn IndexObserver,
    options: crate::InputOptions,
) -> AnalyzerResult<IngestDraft> {
    let data = source.as_slice();
    if data.is_empty() {
        return Err(AnalyzerError::EmptyInput("AV2"));
    }
    let mut stream = Stream::new(source, codecs::AV2, "AV2 OBU", targets::AV2_OBU);
    let mut assembler = Av2Index::new(&mut stream.draft, options);
    let mut start = 0;
    while start < data.len() {
        let end = start + video::av2_unit_len(&data[start..]);
        stream.record(start..end, start..end, observer)?;
        assembler.record(source, &mut stream.draft)?;
        start = end;
    }
    assembler.finish(&mut stream.draft)?;
    Ok(stream.draft)
}

pub(super) fn av2_unresolved(error: &(dyn std::error::Error + 'static)) -> bool {
    use codec_av2::assembly::Av2AssemblyError;
    std::iter::successors(Some(error), |e| e.source()).any(|e| {
        matches!(
            e.downcast_ref::<Av2CodecError>(),
            Some(Av2CodecError::Assembly {
                problem: Av2AssemblyError::UnresolvedLayerConfig(_)
                    | Av2AssemblyError::UnresolvedAtlas(_)
                    | Av2AssemblyError::MissingSequence(_)
                    | Av2AssemblyError::MissingMultiFrame(_)
                    | Av2AssemblyError::MissingFilmGrain(_)
                    | Av2AssemblyError::MissingQuantizationMatrix(_)
                    | Av2AssemblyError::MissingContent(_)
                    | Av2AssemblyError::UnsupportedExternalParameter(_),
                ..
            })
        )
    })
}

/// Report after attaching the transport's physical NAL origins. An unusable
/// buffering period need not invalidate an otherwise decodable picture.
#[derive(Default)]
#[must_use]
pub(crate) struct VvcIssues {
    period: Option<(VvcSeiSource, codec_h26x::VvcSeiIssue)>,
    failure: Option<VvcOrderFailure>,
}

impl VvcIssues {
    pub(crate) fn report(self, draft: &mut IngestDraft) {
        use crate::{DiagnosticId, DiagnosticIssue, DiagnosticSeverity};
        use codec_h26x::VvcSeiIssue;
        if let Some((source, issue)) = self.period {
            let unit = &draft.sub_units[source.unit.0 as usize];
            let reason = match issue {
                VvcSeiIssue::Truncated => "truncated payload",
                VvcSeiIssue::Invalid(reason) => reason,
            };
            let packet_id = assembly_packet(draft, source.unit);
            let issues = &mut draft.container_configs.issues;
            issues.push(DiagnosticIssue {
                evidence: None,
                id: DiagnosticId(issues.len() as u32),
                severity: DiagnosticSeverity::Warning,
                code: "VVC_BUFFERING_PERIOD_INVALID".into(),
                title: "Invalid VVC buffering period".into(),
                detail: format!(
                    "VVC buffering period at NAL bytes {}..{}, RBSP byte {} ({reason})",
                    unit.byte_range.start, unit.byte_range.end, source.rbsp_byte
                ),
                frame_id: Some(unit.frame_id),
                packet_id,
                timestamp_ms: None,
                measured_ms: None,
                threshold_ms: None,
            });
        }
        if let Some(failure) = self.failure {
            failure.report(draft);
        }
    }
}

impl VvcOrderFailure {
    pub(crate) fn report(self, draft: &mut IngestDraft) {
        // The reference index retains every failure. Only a known physical
        // origin warrants a diagnostic on an individual physical NAL.
        if let Some(unit) = self.origin {
            assembly_issue(draft, unit, codecs::VVC, &self.error);
        }
    }
}

// A failed assembly can share a record with a valid picture. Report the
// rejected input without corrupting the other pictures or the next delimiter.
fn unresolved(
    draft: &mut IngestDraft,
    id: SubUnitId,
    error: &(impl Diagnostic + std::error::Error + 'static),
) {
    let frame = draft.sub_units[id.0 as usize].frame_id;
    assembly_issue(
        draft,
        id,
        draft.frames[frame.0 as usize].codec.clone(),
        error,
    );
}

fn assembly_packet(draft: &IngestDraft, id: SubUnitId) -> Option<PacketId> {
    let frame = draft.sub_units[id.0 as usize].frame_id;
    draft.container_configs.mpegts.unit(frame, id).map_or_else(
        || {
            draft
                .frames
                .get(frame.0 as usize)?
                .packet_ids
                .first()
                .copied()
        },
        |nal| nal.packet,
    )
}

fn assembly_issue(
    draft: &mut IngestDraft,
    id: SubUnitId,
    codec: CodecKind,
    error: &(impl Diagnostic + std::error::Error + 'static),
) {
    use crate::{DiagnosticId, DiagnosticIssue, DiagnosticSeverity};
    use codec_vvc::VvcCodecError;
    let packet_id = assembly_packet(draft, id);
    let unit = &mut draft.sub_units[id.0 as usize];
    let reason = error
        .diagnostic()
        .map_or("unresolved", |reason| reason.code());
    unit.label.push_str(&format!(" (assembly: {reason})"));
    // Live and transport readers index NALs before appending the media
    // frame. Its ID is already stable, packet and clock bindings may not be.
    let index = unit.frame_id.0 as usize;
    let mut timestamp_ms = None;
    if index < draft.frames.len() {
        let frame = &mut draft.frames[index];
        if frame.sub_units.len() == 1 {
            frame.summary.clone_from(&unit.label);
        }
        if frame.is_corrupted {
            // The record integrity check already reports the framing failure.
            return;
        }

        timestamp_ms = draft
            .container_configs
            .ivf
            .header
            .as_ref()
            .and_then(|h| h.time_base())
            .map(|_| frame.pts_ms);
    }
    let source: &(dyn std::error::Error + 'static) = error;
    let (code, severity) = if codec == codecs::AV2 {
        if av2_unresolved(source) {
            ("AV2_ASSEMBLY_UNRESOLVED", DiagnosticSeverity::Warning)
        } else {
            ("AV2_ASSEMBLY_INVALID", DiagnosticSeverity::Error)
        }
    } else if matches!(
        source.downcast_ref::<VvcCodecError>(),
        Some(VvcCodecError::MissingParameterSet { .. } | VvcCodecError::Unsupported { .. })
    ) {
        ("VVC_ASSEMBLY_UNRESOLVED", DiagnosticSeverity::Warning)
    } else {
        ("VVC_ASSEMBLY_INVALID", DiagnosticSeverity::Error)
    };
    let issues = &mut draft.container_configs.issues;
    issues.push(DiagnosticIssue {
        evidence: None,
        id: DiagnosticId(issues.len() as u32),
        severity,
        code: code.into(),
        title: format!("{} assembly failed", codec.short_name()),
        detail: format!(
            "{} at bytes {}..{} ({reason})",
            codec.short_name(),
            unit.byte_range.start,
            unit.byte_range.end
        ),
        frame_id: Some(unit.frame_id),
        packet_id,
        timestamp_ms,
        measured_ms: None,
        threshold_ms: None,
    });
}

fn dimensions(draft: &mut IngestDraft, size: Option<(u32, u32)>) {
    let track = &mut draft.tracks[0];
    if let Some((width, height)) = size.filter(|_| track.width.is_none()) {
        track.width = Some(width);
        track.height = Some(height);
    }
}

// The persistent map shares unchanged slots across restart points, including
// sets declared in an earlier CLVS that have yet to be activated.
type VvcSlots = imbl::OrdMap<VvcParameter, VvcOrigin>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcOrigin {
    Unit(SubUnitId),
    Declared(FrameId),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum VvcParameter {
    Vps(u8),
    Sps(u8),
    Pps(u8),
    Aps(VvcApsType, u8),
}

impl VvcParameter {
    fn key(nal: &VvcNalUnit) -> Option<Self> {
        let id = nal.parameter_set_id()?;
        Some(match nal.syntax() {
            VvcSyntax::Vps(_) => Self::Vps(id),
            VvcSyntax::Sps(_) => Self::Sps(id),
            VvcSyntax::Pps(_) => Self::Pps(id),
            VvcSyntax::Aps(aps) => Self::Aps(aps.aps_params_type, id),
            _ => return None,
        })
    }
}

fn vvc_sets(cfg: &VvcConfig) -> impl Iterator<Item = &VvcNalUnit> {
    cfg.vps()
        .into_iter()
        .chain([cfg.sps(), cfg.pps()])
        .chain(cfg.aps())
}

#[derive(Debug, Clone, Default)]
pub(crate) struct VvcOrigins {
    sei: vvc_metadata::Sources,
    sequence: vvc_metadata::SequenceHistory,
    position: Option<VvcAssemblyPosition>,
    references: VvcReferenceTracker,
    declared: Option<(FrameId, VvcConfig)>,
    positions: VvcSlots,
    active: Arc<[SubUnitId]>,
    selected_slots: VvcSlots,
}

impl VvcOrigins {
    fn reset(&mut self) {
        // Physical evidence was captured independently, before extraction.
        let sei = std::mem::take(&mut self.sei);
        *self = Self::default();
        if matches!(sei, vvc_metadata::Sources::Projected(_)) {
            self.sei = sei;
        }
    }

    // RFC 9328 SDP carries no APS. An SPS/PPS-only declaration can
    // therefore be completed by APS physically present in the first AU.
    fn matches(config: &VvcConfig, active: &VvcConfig) -> bool {
        config.same_base_sets(active) && (config.aps().is_empty() || config.aps() == active.aps())
    }

    // Equal parameter bytes do not establish continuity across an assembler
    // reset. A fresh announcement, if present, belongs to the new timeline.
    fn check_continuity<T>(&mut self, au: &VvcAccessUnit<T>) {
        if self.position.as_ref().is_some_and(|p| !au.follows(p)) {
            self.reset();
        }
        if self
            .declared
            .as_ref()
            .is_some_and(|(_, config)| !Self::matches(config, au.config()))
        {
            self.declared = None;
        }
    }

    pub(crate) fn declare(&mut self, au: &VvcAccessUnit, id: FrameId, config: VvcConfig) {
        self.check_continuity(au);
        if Self::matches(&config, au.config()) {
            self.declared = Some((id, config));
        } else {
            *self = Self::default();
        }
    }

    fn observe<T>(&mut self, units: &[(VvcNalUnit, T)], origin: impl Fn(usize) -> SubUnitId) {
        for (index, (nal, _)) in units.iter().enumerate() {
            let Some(key) = VvcParameter::key(nal) else {
                continue;
            };
            self.positions.insert(key, VvcOrigin::Unit(origin(index)));
        }
    }

    fn selected(&mut self, cfg: &VvcConfig) -> Option<Arc<[SubUnitId]>> {
        let sources = || {
            vvc_sets(cfg).map(|nal| match self.positions.get(&VvcParameter::key(nal)?)? {
                VvcOrigin::Unit(id) => Some(*id),
                VvcOrigin::Declared(_) => None,
            })
        };
        if !sources().eq(self.active.iter().copied().map(Some)) {
            self.active = sources().collect::<Option<Arc<_>>>()?;
        }
        Some(self.active.clone())
    }

    // Compare only the selected slots in VvcConfig order. Updating an
    // unrelated PPS must not copy a shared active map on every picture.
    fn selected_slots(&mut self, cfg: &VvcConfig) -> Option<VvcSlots> {
        let sources = || {
            vvc_sets(cfg).map(|nal| {
                let key = VvcParameter::key(nal)?;
                let source = *self.positions.get(&key)?;
                Some((key, source))
            })
        };
        let previous = self
            .selected_slots
            .iter()
            .map(|(k, v)| Some((k.clone(), *v)));
        if !sources().eq(previous) {
            self.selected_slots = sources().collect::<Option<VvcSlots>>()?;
        }
        Some(self.selected_slots.clone())
    }
}

fn missing_vvc_zero(draft: &mut IngestDraft, id: SubUnitId) {
    let record = draft.sub_units[id.0 as usize].frame_id;
    let frame = &mut draft.frames[record.0 as usize];
    frame.is_corrupted = true;
    frame.summary.push_str(" (missing required zero_byte)");
    draft.packets[frame.index]
        .summary
        .clone_from(&frame.summary);
    draft
        .container_configs
        .video_assembly
        .vvc_missing_zero
        .insert(record);
}

fn commit_vvc(draft: &mut IngestDraft, au: VvcAccessUnit<SubUnitId>, origins: &mut VvcOrigins) {
    let units = au.units();
    let group = units[0].1.0 as usize..units[units.len() - 1].1.0 as usize + 1;
    draft.container_configs.video_assembly.bind_vvc_sei(
        units.iter().map(|u| u.1),
        |i| au.timing(i),
        |i| au.face_video_context(i),
    );
    commit_vvc_group(draft, au, group, origins);
}

fn commit_vvc_group(
    draft: &mut IngestDraft,
    au: VvcAccessUnit<SubUnitId>,
    group: Range<usize>,
    origins: &mut VvcOrigins,
) {
    let units = au.units();
    let assembly = &mut draft.container_configs.video_assembly;
    if assembly
        .attach_vvc(&draft.sub_units, group, &au, |i| units[i].1)
        .is_none()
    {
        origins.reset();
        if let vvc_metadata::Sources::Projected(pending) = &mut origins.sei {
            *pending = Default::default();
        }
        return;
    }
    let issues = assembly.bind_vvc_origins(origins, &au, |i| units[i].1);
    let picture = assembly.frames.last().expect("attached VVC picture");
    let frame = &mut draft.frames[picture.record.0 as usize];
    frame.kind = if au.can_start_stream() {
        FrameKind::VideoKey
    } else {
        FrameKind::VideoDelta
    };
    let size = picture.display_size;
    issues.report(draft);
    dimensions(draft, size);
}

fn unit_at(units: &SnapshotVec<SubUnit>, offset: usize) -> Option<SubUnitId> {
    let i = units.partition_point(|u| u.byte_range.start < offset);
    units
        .get(i)
        .filter(|u| u.byte_range.start == offset)
        .map(|u| u.id)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Av2End {
    Recording,
    Bitstream,
}

/// The same assembler spans raw OBUs and successive IVF payloads. A physical
/// record boundary is not a flush. Only the codec delimiter or EOF can commit.
pub(super) struct Av2Index {
    assembler: Av2TemporalAssembler,
    selector: Option<Box<Av2PointCursor>>,
    order: Av2History,
}

impl Av2Index {
    pub(super) fn new(draft: &mut IngestDraft, options: crate::InputOptions) -> Self {
        let end = options.av2_end();
        draft.container_configs.video_assembly.begin_av2(options);
        Self {
            selector: options
                .av2_operating_point()
                .map(|p| Av2PointCursor::new(Av2OperatingPointAssembler::new(p), None)),
            assembler: match end {
                Av2End::Recording => Av2TemporalAssembler::for_random_access(),
                Av2End::Bitstream => Av2TemporalAssembler::default(),
            },
            order: Av2History::default(),
        }
    }

    fn reset(&mut self) {
        self.assembler.reset();
        self.order.reset();
    }

    pub(super) fn record(
        &mut self,
        source: &ByteSource,
        draft: &mut IngestDraft,
    ) -> AnalyzerResult<()> {
        let frame = draft.frames.last().expect("indexed AV2 record");
        let damaged = frame.is_corrupted;
        let strict =
            self.selector.is_some() || draft.container_configs.video_assembly.av2_complete_stream();
        if strict && (damaged || frame.sub_units.is_empty()) {
            return Err(AnalyzerError::InvalidRange(format!(
                "Damaged or empty AV2 record #{}",
                frame.id.0
            )));
        }
        let end = draft.sub_units.len();
        for i in end - frame.sub_units.len()..end {
            let unit = &draft.sub_units[i];
            if !matches!(
                unit.kind,
                SubUnitKind::Tagged {
                    schema: crate::units::AV2_OBU,
                    ..
                }
            ) {
                // The syntax reader retained a broken OBU or an unexamined tail.
                if strict {
                    return Err(AnalyzerError::InvalidRange(format!(
                        "Incomplete AV2 indexing at byte {}",
                        unit.byte_range.start
                    )));
                }
                self.reset();
                continue;
            }
            let id = unit.id;
            let offset = unit.byte_range.start;
            let bytes = source.slice_bytes(unit.byte_range.clone())?;
            let obu = match Av2Obu::decode_exact(bytes) {
                Ok(obu) => obu,
                Err(error) if strict => {
                    return Err(error).diagnose(AnalyzerError::InvalidRecord);
                }
                Err(error) => {
                    self.reset();
                    unresolved(draft, id, &error);
                    continue;
                }
            };
            let result = self.assembler.push(offset, obu);
            self.result(draft, id, result)?;
        }
        if damaged {
            // A truncated last payload can still begin with the delimiter
            // that completed the preceding, undamaged TU.
            self.reset();
        }
        Ok(())
    }

    pub(super) fn finish(mut self, draft: &mut IngestDraft) -> AnalyzerResult<()> {
        let complete = draft.container_configs.video_assembly.av2_complete_stream();
        if let Some(id) = draft.sub_units.last().map(|u| u.id) {
            let result = self.assembler.finish();
            self.result(draft, id, result)?;
        }
        if self.selector.is_some() && self.order.last.is_none() {
            return Err(AnalyzerError::EmptyInput("AV2 operating point"));
        }
        if complete {
            self.assembler
                .finish_bitstream()
                .diagnose(AnalyzerError::InvalidRecord)?;
            if let Some(choice) = self.selector {
                choice
                    .selector
                    .finish_bitstream()
                    .diagnose(AnalyzerError::InvalidRecord)?;
            }
            draft
                .container_configs
                .video_assembly
                .finish_av2(self.order)?;
        }
        finalize(draft);
        Ok(())
    }

    fn result(
        &mut self,
        draft: &mut IngestDraft,
        trigger: SubUnitId,
        result: Result<Option<Av2TemporalUnit>, Av2CodecError>,
    ) -> AnalyzerResult<()> {
        match result {
            Ok(Some(tu)) => {
                let selected = if let Some(cursor) = &mut self.selector {
                    let (first, choice) = cursor.select(
                        &mut draft.container_configs.video_assembly,
                        &draft.sub_units,
                        &self.assembler,
                        &tu,
                        |offset| unit_at(&draft.sub_units, offset),
                    )?;
                    if choice.unit.is_none() {
                        // A whole IVF record may have no retained instruction.
                        // Keep its validated coverage until the next selected
                        // frame, without creating a sample configuration.
                        self.order.recording_start.get_or_insert(first);
                        return Ok(());
                    }
                    Some(choice)
                } else {
                    None
                };
                commit_av2(
                    draft,
                    Av2Group {
                        full: &tu,
                        selected: selected.as_ref(),
                    },
                    &mut self.order,
                )?;
            }
            Ok(None) => {}
            Err(error)
                if self.selector.is_some()
                    || draft.container_configs.video_assembly.av2_complete_stream() =>
            {
                return Err(error).diagnose(AnalyzerError::InvalidRecord);
            }
            Err(error) => {
                // On a failed delimiter push the assembler already retained
                // that delimiter for the next TU. Do not discard it again.
                self.order.reset();
                let failed = error
                    .assembly_offset()
                    .and_then(|offset| unit_at(&draft.sub_units, offset));
                unresolved(draft, failed.unwrap_or(trigger), &error);
            }
        }
        Ok(())
    }
}

fn commit_av2(
    draft: &mut IngestDraft,
    input: Av2Group<'_>,
    order: &mut Av2History,
) -> AnalyzerResult<()> {
    let tu = input
        .unit()
        .ok_or(AnalyzerError::EmptyInput("AV2 operating point"))?;
    let units = &draft.sub_units;
    let first = unit_at(units, tu.obus()[0].offset).expect("indexed delimiter");
    let complete = draft.container_configs.video_assembly.av2_complete_stream();
    if !complete {
        order.recording_start.get_or_insert(first);
        if tu.frames().is_empty() {
            // The OBUs remain inspectable. There is no decoder step,
            // display instruction or new reference snapshot for this TU.
            return Ok(());
        }
    }
    let incomplete = || {
        AnalyzerError::InvalidRange(format!(
            "Incomplete AV2 temporal unit or reference history at byte {}",
            tu.obus()[0].offset
        ))
    };
    let full = input.full;
    let last = units[first.0 as usize + full.obus().len() - 1].frame_id;
    if draft.frames[last.0 as usize].is_corrupted {
        order.reset();
        return Ok(());
    }
    let Some(added) = draft.container_configs.video_assembly.attach_av2(
        units,
        first,
        input,
        order,
        None,
        |offset| unit_at(units, offset),
    ) else {
        order.reset();
        if complete || draft.container_configs.video_assembly.av2_point.is_some() {
            return Err(incomplete());
        }
        return Ok(());
    };
    for (i, (frame, index)) in tu.frames().iter().zip(added).enumerate() {
        let assembled = &draft.container_configs.video_assembly.frames[index];
        let row = &mut draft.frames[assembled.record.0 as usize];
        let show = frame.output() == Av2Output::ShowExisting;
        let resolved = !show
            || matches!(
                draft
                    .container_configs
                    .video_assembly
                    .av2_sources(units[assembled.coded.start].id),
                Some(Av2FrameSources::ShowExisting(_))
            );
        if row.kind == FrameKind::Unit && resolved {
            // An access point later in an IVF record cannot make the whole
            // record independently restartable, nor can a fragmented prefix.
            let aligned = draft.container_configs.ivf.header.is_none()
                || row.sub_units.first() == Some(&first);
            row.kind = if i == 0 && aligned && tu.is_closed_random_access() {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
        }
    }
    order.ivf_clock.observe(draft, last, full, tu);
    if tu.decode_step() != Av2DecodeStep::DiscardLeading {
        dimensions(draft, tu.display_size());
    }
    Ok(())
}

fn finalize(draft: &mut IngestDraft) {
    let mut gop = 0u32;
    let mut indexed = false;
    for row in draft.frames.iter_mut() {
        if row.kind == FrameKind::VideoKey {
            gop = gop.saturating_add(1);
        }
        indexed |= matches!(row.kind, FrameKind::VideoKey | FrameKind::VideoDelta);
        row.gop_index = gop;
    }
    if let Some(caps) = draft.container_configs.video_track.as_deref_mut() {
        caps.indexed = indexed;
        if draft
            .container_configs
            .video_assembly
            .frames()
            .iter()
            .any(|f| {
                f.reconstruction_supported
                    && (matches!(f.syntax, FrameSyntax::Vvc { .. })
                        || draft.frames[f.record.0 as usize].kind == FrameKind::VideoKey
                        || f.open_start(
                            &draft.frames[f.record.0 as usize],
                            draft.container_configs.ivf.header.is_some(),
                        ))
            })
        {
            caps.preview_compatible = true;
            caps.reason = None;
        }
    }
}

struct Stream<'a> {
    source: &'a ByteSource,
    draft: IngestDraft,
    reader: video::Track,
    target: InspectTarget,
    label: &'static str,
}

impl<'a> Stream<'a> {
    fn new(
        source: &'a ByteSource,
        codec: CodecKind,
        label: &'static str,
        target: InspectTarget,
    ) -> Self {
        let mut draft = IngestDraft::default();
        draft.container_configs.video_track = Some(capabilities());
        draft.tracks.push(MediaTrack {
            id: TrackId(0),
            kind: TrackKind::Video,
            codec,
            label: label.to_owned(),
            timescale: 0,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        });
        Self {
            source,
            draft,
            reader: video::Track::default(),
            target,
            label,
        }
    }

    fn record(
        &mut self,
        packet: Range<usize>,
        payload: Range<usize>,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<()> {
        observer.checkpoint(IndexPhase::Reading {
            offset: packet.start,
            bytes: self.source.as_slice().len(),
        })?;
        let draft = &mut self.draft;
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let packet_id = PacketId(index as u32);
        let mut sub_units = Vec::new();
        let track = &mut draft.tracks[0];
        let result = self.reader.index(
            draft.container_configs.video.get(&track.codec),
            video::Packet {
                bytes: self.source.slice_bytes(payload.clone())?,
                start: payload.start,
                id,
                kind: FrameKind::Unit,
                framing: video::Framing::Unit,
                truncated: false,
                units: &mut draft.sub_units,
                children: &mut sub_units,
            },
        );
        let unit = sub_units
            .first()
            .and_then(|id| draft.sub_units.get(id.0 as usize));
        let summary = match unit {
            Some(u) => u.label.clone(),
            None => format!("Damaged {} ({}B)", self.label, payload.len()),
        };
        draft.packets.push(PacketRecord {
            id: packet_id,
            index,
            arrival_us: 0,
            protocol: self.label.to_owned(),
            seq: None,
            byte_range: packet.clone(),
            frame_id: Some(id),
            extra_frame_ids: Vec::new(),
            inspect_target: self.target,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id,
            track_id: track.id,
            index,
            kind: result.kind,
            codec: track.codec.clone(),
            dts_ms: 0,
            pts_ms: 0,
            cts_ms: 0,
            duration_ms: None,
            byte_range: packet,
            payload_range: payload,
            gop_index: 0,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted: result.damaged,
            is_error_propagated: false,
            summary,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vvc_selected_slots_share_only_unchanged_active_origins() {
        let bytes = include_bytes!("../../tests/vtm.vvc");
        let stream = VvcAnnexB::decode_exact(&bytes[..]).unwrap();
        let sets = stream.units()[1..5].iter().map(|n| &n.nal);
        let cfg = VvcConfig::try_from_active_parameter_sets(sets).unwrap();
        let mut origins = VvcOrigins::default();
        for (i, nal) in vvc_sets(&cfg).enumerate() {
            let source = if i < 2 {
                VvcOrigin::Declared(FrameId(0))
            } else {
                VvcOrigin::Unit(SubUnitId(i as u32))
            };
            origins
                .positions
                .insert(VvcParameter::key(nal).unwrap(), source);
        }
        let inactive = VvcParameter::Pps(1);
        origins
            .positions
            .insert(inactive.clone(), VvcOrigin::Unit(SubUnitId(4)));
        let first = origins.selected_slots(&cfg).unwrap();
        assert_eq!(first.len(), 4);
        assert!(!first.contains_key(&inactive));
        origins
            .positions
            .insert(inactive, VvcOrigin::Unit(SubUnitId(5)));
        assert!(first.ptr_eq(&origins.selected_slots(&cfg).unwrap()));
        let alf = VvcParameter::key(&cfg.aps()[0]).unwrap();
        origins
            .positions
            .insert(alf.clone(), VvcOrigin::Unit(SubUnitId(6)));
        let changed = origins.selected_slots(&cfg).unwrap();
        assert!(!changed.ptr_eq(&first));
        assert_eq!(first[&alf], VvcOrigin::Unit(SubUnitId(2)));
        assert_eq!(changed[&alf], VvcOrigin::Unit(SubUnitId(6)));
        origins.positions.remove(&alf);
        assert!(origins.selected_slots(&cfg).is_none());
    }

    #[test]
    fn external_tu_uses_only_the_real_sample_and_the_selected_parameter_origin() {
        const IVF: &[u8] = include_bytes!("../../tests/svt-av2.ivf");
        // A file may put the configuration after the coded sample on disk
        // even though its description is indexed first.
        let mut assembler = Av2TemporalAssembler::default();
        let sequence = Av2Obu::decode_exact(&IVF[46..68]).unwrap();
        let clk = Av2Obu::decode_exact(&IVF[68..286]).unwrap();
        assembler
            .install_external_parameters(500, &[sequence])
            .unwrap();
        let tu = assembler.assemble_external_unit(68, vec![clk]).unwrap();
        let mut units = SnapshotVec::default();
        for (kind, byte_range) in [
            (Av2ObuType::SequenceHeader, 500..522),
            (Av2ObuType::ClosedLoopKey, 68..286),
        ] {
            units.push(SubUnit {
                id: SubUnitId(units.len() as u32),
                frame_id: FrameId(units.len() as u32),
                kind: av2_kind(kind),
                inspect_target: targets::AV2_OBU,
                byte_range,
                label: String::new(),
            });
        }
        let mut index = AssemblyIndex::default();
        let mut order = Av2History::default();
        let first = SubUnitId(1);
        assert!(
            index
                .attach_av2(&units, first, (&tu).into(), &mut order, None, |_| None)
                .is_none()
        );
        assert!(
            index
                .attach_av2(&units, first, (&tu).into(), &mut order, None, |_| Some(
                    first
                ))
                .is_none()
        );
        assert!(index.frames().is_empty());
        let origin = |offset| (offset == 500).then_some(SubUnitId(0));
        assert_eq!(
            index.attach_av2(&units, first, (&tu).into(), &mut order, None, origin),
            Some(0..1)
        );
        let assembled = &index.frames()[0];
        assert_eq!(assembled.record, FrameId(1));
        assert_eq!(assembled.group, 1..2);
        assert_eq!(assembled.coded, 1..2);
        assert!(matches!(
            assembled.syntax,
            FrameSyntax::Av2 {
                sequence: SubUnitId(0),
                access: Av2RandomAccess::Closed,
                ..
            }
        ));
        assert!(index.for_unit(SubUnitId(0)).next().is_none());
        assert!(
            index
                .attach_av2(&units, first, (&tu).into(), &mut order, None, origin)
                .is_none()
        );
        assert_eq!(index.frames().len(), 1);
    }
}
