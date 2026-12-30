//! H.266 V4 D.2.2. Repetitions are limited per physical PU. Content
//! agreement is checked per target over the complete multi-layer AU.

mod alpha;
mod declarations;
mod depth;
mod face;
pub use face::{
    VvcFaceVideoAssociation, VvcFaceVideoBaseSource, VvcFaceVideoContext, VvcFaceVideoUpdate,
};
mod inclusion;
mod lighting;
mod masks;
mod neural;
mod omni;
mod optimization;
mod packed;
mod processing;
mod signed;
pub use neural::{VvcNeuralUpdate, VvcNeuralUpdateKind};
pub use omni::VvcOmnidirectionalSources;
pub use processing::{VvcProcessingUpdate, VvcProcessingUpdateKind};
pub use signed::{VvcSignedContentAssociation, VvcSignedContentUpdate};
mod regions;
mod targets;
mod text;
mod timing;
mod transfer;
mod transforms;
pub(in crate::access) use alpha::ActivePictures;
pub(in crate::access) use declarations::{CvsDeclarations, SdiBinding};
pub(in crate::access) use depth::DepthBindings;
pub use inclusion::VvcParameterSetsInclusionInfo;
pub(in crate::access) use inclusion::{
    History as InclusionHistory, References as InclusionReferences,
};
use lighting::Declaration;
pub use lighting::{VvcLighting, VvcLightingSignal};
pub(in crate::access) use masks::MaskPicture;
pub(crate) use masks::{MaskGeometry, MaskInput};
pub(crate) use omni::Grid as OmniGrid;
pub(crate) use optimization::OptimizationInput;
pub(crate) use packed::{Grid as PackedGrid, Input as PackedInput, List as PackedList};
pub(in crate::access) use targets::PictureTargets;
pub(crate) use targets::{OmniInput, OutputSignals};
pub use text::VvcTextDescriptionUpdate;
pub(crate) use text::{TextGroup, TextRecord};
pub(in crate::access) use timing::{BpLimits, BpPictures, CvsBuffering, SliLayer, TimingOls};
pub(crate) use transforms::TransformGroup;
pub use transforms::{VvcColourTransformState, VvcColourTransformUpdate};

use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluType, VvcSyntax,
    access::{VvcTimingContext, layers::bit},
};
use bytes::Bytes;
use codec_h26x::{
    SeiPayload, VvcDependentRap, VvcExtendedDrap, VvcFieldInfo, VvcFilmGrainSignal,
    VvcNestingTargets, VvcPictureStructure, VvcSeiMessages,
};
use std::{borrow::Cow, collections::HashMap, sync::Arc};
use wire_codec::{WireCodecError, ebsp::unescape_ebsp_to_rbsp};

const MAX_IDENTICAL: usize = 4;
type Counts = HashMap<(u32, Bytes), u8>;

/// A local source before and after removal of discarded NALs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Source {
    raw: usize,
    kept: usize,
    offset: u32,
}

impl Source {
    fn location(self, physical: bool) -> (usize, u32) {
        (if physical { self.raw } else { self.kept }, self.offset)
    }
}

/// A PU with at most four constrained payloads needs neither an RBSP
/// buffer nor a table. Remember only the relevant source NAL indices.
#[derive(Clone, Default)]
pub(in crate::access) struct PuSei {
    total: usize,
    pending: [Option<usize>; MAX_IDENTICAL],
    counts: Option<Counts>,
    neural: neural::Pu,
}

impl PuSei {
    /// Indices are relative to the same append-only NAL list until PU end.
    pub(in crate::access) fn observe<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        index: usize,
    ) -> VvcCodecResult<()> {
        let nal = &units[index].0;
        let VvcSyntax::Sei(messages) = nal.syntax() else {
            return Ok(());
        };
        let added = messages.pu_payload_count();
        if added == 0 {
            return Ok(());
        }
        let total = self.total + added;
        if total > VvcSeiMessages::MAX_PU_PAYLOADS {
            return Err(WireCodecError::LengthOverflow {
                value: total,
                max: VvcSeiMessages::MAX_PU_PAYLOADS,
            }
            .into());
        }
        self.neural.observe(nal, messages, index)?;
        if total <= MAX_IDENTICAL {
            self.pending[self.total] = Some(index);
        } else {
            let counts = self.counts.get_or_insert_with(HashMap::new);
            if self.total <= MAX_IDENTICAL {
                for &prior in self.pending.iter().flatten() {
                    record(counts, &units[prior].0)?;
                }
            }
            record(counts, nal)?;
        }
        self.total = total;
        Ok(())
    }
}

fn rbsp(nal: &VvcNalUnit) -> Bytes {
    // Logical offsets may follow EPBs anywhere in the original NAL.
    match unescape_ebsp_to_rbsp(nal.payload()) {
        Cow::Borrowed(_) => nal.payload().clone(),
        Cow::Owned(bytes) => Bytes::from(bytes),
    }
}

fn payload(rbsp: &Bytes, header: SeiPayload, offset: u32) -> VvcCodecResult<Bytes> {
    let start = offset as usize;
    let end = start
        .checked_add(header.size as usize)
        .filter(|&end| end <= rbsp.len())
        .ok_or_else(|| VvcCodecError::picture("SEI payload outside RBSP"))?;
    Ok(rbsp.slice(start..end))
}

fn record(counts: &mut Counts, nal: &VvcNalUnit) -> VvcCodecResult<()> {
    let VvcSyntax::Sei(messages) = nal.syntax() else {
        unreachable!("only constrained SEI NALs are pending")
    };
    let rbsp = rbsp(nal);
    for (header, offset) in messages.pu_payloads() {
        // Byte equality resolves hash collisions and includes all payload
        // extension and alignment bits, but no sei_message() header.
        let count = counts
            .entry((header.kind, payload(&rbsp, header, offset)?))
            .or_default();
        if usize::from(*count) == MAX_IDENTICAL {
            return Err(VvcCodecError::picture(
                "more than four identical SEI payloads in a picture unit",
            ));
        }
        *count += 1;
    }
    Ok(())
}

// AU target association is independent of both NAL placement and the
// physical PU in which the nested declaration was received. A whole-layer
// declaration must agree with every previously targeted subpicture, even
// if their separate declarations were themselves allowed to differ.
#[derive(Clone)]
enum Target<T = usize> {
    Whole(T),
    Parts(HashMap<u16, T>),
}

impl<T: Copy + Eq> Target<T> {
    fn len(&self) -> usize {
        match self {
            Self::Whole(_) => 1,
            Self::Parts(parts) => parts.len(),
        }
    }

    fn accepts(&mut self, ids: &[u16], value: T) -> bool {
        match self {
            Self::Whole(first) => *first == value,
            Self::Parts(by_id) if ids.is_empty() => {
                // Visit these entries only once, on the transition to Whole.
                let agrees = by_id.values().all(|&seen| seen == value);
                *self = Self::Whole(value);
                agrees
            }
            Self::Parts(by_id) => ids
                .iter()
                .all(|&id| *by_id.entry(id).or_insert(value) == value),
        }
    }
}

// Cap expanded work as well as retained keys: one scalable nesting header
// can select many layers and subpictures for every one of its children.
const MAX_AU_TARGETS: usize = VvcSeiMessages::MAX_LAYER_TARGETS;

// A DU index is local to this AU and is interpreted in its OLS.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Scope {
    Layer(u32),
    Transform { layer: u32, id: u32 },
    Ols(u16),
    Du { class: u16, index: u32 },
}

#[derive(Default)]
struct Content {
    work: usize,
    values: HashMap<(u32, Bytes), usize>,
    targets: HashMap<(u32, Scope), Target>,
}

impl Content {
    fn charge(&mut self, work: usize) -> VvcCodecResult<()> {
        self.work = self.work.saturating_add(work);
        if self.work > MAX_AU_TARGETS {
            return Err(WireCodecError::LengthOverflow {
                value: self.work,
                max: MAX_AU_TARGETS,
            }
            .into());
        }
        Ok(())
    }

    // Hash each exact payload once before expanding its targets.
    // HashMap verifies full key equality, including all extension bytes.
    fn intern(&mut self, kind: u32, bytes: Bytes) -> usize {
        let next = self.values.len();
        *self.values.entry((kind, bytes)).or_insert(next)
    }

    fn agrees(&mut self, kind: u32, scope: Scope, ids: &[u16], value: usize) -> bool {
        self.targets
            .entry((kind, scope))
            .or_insert_with(|| Target::Parts(HashMap::new()))
            .accepts(ids, value)
    }

    fn charge_layers(&mut self, layers: u64, single: u64, ids: &[u16]) -> VvcCodecResult<()> {
        self.charge(
            (layers & single).count_ones() as usize
                + (layers & !single).count_ones() as usize * ids.len().max(1),
        )
    }

    fn add(
        &mut self,
        kind: u32,
        bytes: Bytes,
        mut layers: u64,
        single: u64,
        ids: &[u16],
        transform_id: Option<u32>,
    ) -> VvcCodecResult<usize> {
        self.charge_layers(layers, single, ids)?;
        let value = self.intern(kind, bytes);
        while layers != 0 {
            let layer = layers.trailing_zeros();
            layers &= layers - 1;
            let ids = if single & (1u64 << layer) != 0 {
                &[]
            } else {
                ids
            };
            let scope =
                transform_id.map_or(Scope::Layer(layer), |id| Scope::Transform { layer, id });
            if !self.agrees(kind, scope, ids, value) {
                return Err(VvcCodecError::picture(
                    "different SEI payloads for the same AU target",
                ));
            }
        }
        Ok(value)
    }
}

// Hold the first declaration by reference. The common zero/one-message
// case never materializes a logical RBSP buffer or allocates a table.
struct Pending<'a> {
    nal: &'a VvcNalUnit,
    header: SeiPayload,
    offset: u32,
    layers: u64,
    ids: &'a [u16],
    transform_id: Option<u32>,
}

// D.6.2. Track the width even for a singleton layer. Only a layer
// containing several subpictures contributes to the count agreement.
// A sparse AU does not deactivate the SPS of an absent layer.
#[derive(Clone, Default)]
pub(in crate::access) struct CvsNesting {
    pub(in crate::access) depth: DepthBindings,
    transfer: transfer::History,
    processing: processing::History,
    signed: signed::History,
    neural: neural::History,
    face: face::History,
    region_format: Option<codec_h26x::VvcRegionFormat>,
    packed_formats: packed::Formats,
    ended_layers: u64,
    id_bits: Option<u8>,
    counts: Option<Arc<[u16; VvcLayerId::MAX_ASSIGNED as usize + 1]>>,
}

impl CvsNesting {
    pub(in crate::access) fn end_clvs(&mut self, layers: u64) {
        self.ended_layers |= layers;
        self.depth.end(layers);
        self.transfer.end(layers);
        self.processing.end(layers);
        self.neural.end(layers);
        self.face.end(layers);
    }

    pub(in crate::access) fn begin<'a>(
        &self,
        start: bool,
        layers: u64,
        pictures: impl IntoIterator<Item = (VvcLayerId, u16, bool, bool)>,
        same_timing: bool,
        map: &'a TimingOls,
    ) -> AuSei<'a> {
        // The next CVS can close a previous verification period. Preserve
        // that small structural history until this AU has been checked.
        let mut current = if start {
            Self {
                signed: self.signed.clone(),
                ..Self::default()
            }
        } else {
            self.clone()
        };
        current.depth.advance();
        let mut present = 0;
        let mut starts = 0;
        let mut first_irap = 0;
        for (layer, count, clvss, immediate) in pictures {
            present |= bit(layer);
            if clvss {
                starts |= bit(layer);
                if immediate {
                    first_irap |= bit(layer);
                }
            }
            let i = usize::from(layer.get());
            if count != current.counts.as_ref().map_or(1, |counts| counts[i]) {
                let counts = current
                    .counts
                    .get_or_insert_with(|| Arc::new([1; VvcLayerId::MAX_ASSIGNED as usize + 1]));
                Arc::make_mut(counts)[i] = count;
            }
        }
        current.ended_layers &= !starts;
        current.depth.end(starts);
        current.transfer.end(starts);
        current.processing.end(starts);
        current.neural.end(starts);
        current.face.end(starts);
        let mut single = layers;
        if let Some(counts) = current.counts.as_ref() {
            for (i, &count) in counts.iter().enumerate() {
                if count > 1 {
                    single &= !(1u64 << i);
                }
            }
        }
        let mut au = AuSei::new(layers, single, same_timing, map);
        au.nesting = current;
        au.first_irap = first_irap;
        // Nested signalling can target a whole CVS. Only an actual PU
        // in this AU has a picture subject to an output decision.
        au.targets = PictureTargets::new(present);
        au.targets.lighting.starts = starts;
        au
    }

    fn check(
        &mut self,
        messages: &VvcSeiMessages,
        layer: u8,
        map: &TimingOls,
        multiple: u64,
        content: &mut Content,
    ) -> VvcCodecResult<()> {
        messages.validate_ols_count(map.count())?;
        for (targets, subpictures) in messages.nesting_scopes(layer) {
            let layers = match targets {
                VvcNestingTargets::Layers(mask) => mask,
                VvcNestingTargets::Ols(ids) => {
                    // D.2.2 and D.6.2 use the lowest layer over *all* OLSs
                    // named by this wrapper, including non-timing payloads.
                    let mut layers = 0u64;
                    for &id in ids {
                        layers |= map
                            .layers(id)
                            .ok_or_else(|| VvcCodecError::picture("unknown nesting OLS"))?;
                    }
                    if layers.trailing_zeros() != u32::from(layer) {
                        return Err(VvcCodecError::picture(
                            "scalable nesting OLS layer mismatch",
                        ));
                    }
                    layers
                }
            };
            if let Some((bits, _)) = subpictures
                && *self.id_bits.get_or_insert(bits) != bits
            {
                return Err(VvcCodecError::picture(
                    "different nested subpicture ID widths in a CVS",
                ));
            }
            let Some(counts) = self.counts.as_ref() else {
                continue;
            };
            let mut mask = layers & multiple;
            content.charge(mask.count_ones() as usize)?;
            let mut expected = None;
            while mask != 0 {
                let count = counts[mask.trailing_zeros() as usize];
                if *expected.get_or_insert(count) != count {
                    return Err(VvcCodecError::picture(
                        "different SPS subpicture counts in nested target layers",
                    ));
                }
                if subpictures.is_some_and(|(_, ids)| ids.len() > usize::from(count)) {
                    return Err(VvcCodecError::picture(
                        "too many nested subpictures for SPS",
                    ));
                }
                mask &= mask - 1;
            }
        }
        Ok(())
    }
}

/// H.266 D.12.4 and D.12.8. Physical headers suffice for whole-picture
/// indications. A partial target requires the actual SH, which is only
/// available in the independent or layered PU assembler.
#[derive(Default)]
pub(in crate::access) struct DrapTargets {
    ineligible: u64,
    sources: HashMap<(u8, Option<u16>), Sources>,
}

#[derive(Default)]
struct Sources {
    drap: Option<usize>,
    extended: Option<(usize, VvcExtendedDrap)>,
}

impl Sources {
    fn record(&mut self, index: usize, indication: VvcDependentRap) {
        match indication {
            VvcDependentRap::Drap => {
                self.drap.get_or_insert(index);
            }
            VvcDependentRap::Extended(e) => {
                self.extended.get_or_insert((index, e));
            }
        }
    }

    fn first(&self) -> usize {
        self.drap
            .into_iter()
            .chain(self.extended.map(|v| v.0))
            .min()
            .expect("RAP signal")
    }

    fn bind(&self, region: Option<usize>, slices: std::ops::Range<usize>) -> super::RapBinding {
        super::RapBinding {
            region,
            slices,
            drap: self.drap,
            extended: self.extended,
        }
    }
}

impl DrapTargets {
    fn insert(
        &mut self,
        mut layers: u64,
        whole: u64,
        ids: &[u16],
        index: usize,
        indication: VvcDependentRap,
    ) {
        // The same expansion as Content::add. Duplicates share one source.
        while layers != 0 {
            let layer = layers.trailing_zeros() as u8;
            layers &= layers - 1;
            if whole & (1u64 << layer) != 0 {
                self.sources
                    .entry((layer, None))
                    .or_default()
                    .record(index, indication);
            } else {
                for &id in ids {
                    self.sources
                        .entry((layer, Some(id)))
                        .or_default()
                        .record(index, indication);
                }
            }
        }
    }

    pub(in crate::access) fn check_whole(&self) -> Result<(), (usize, VvcCodecError)> {
        if let Some(source) = self
            .sources
            .iter()
            .filter(|((layer, id), _)| id.is_none() && self.ineligible & (1u64 << layer) != 0)
            .map(|(_, sources)| sources.first())
            .min()
        {
            return Err((source, Self::error()));
        }
        Ok(())
    }

    pub(super) fn bind(&self, picture: &mut super::Picture) -> Result<(), (usize, VvcCodecError)> {
        if self.sources.is_empty() {
            return Ok(());
        }
        let layer = picture.header.nuh_layer_id.get();
        if let Some(sources) = self.sources.get(&(layer, None)) {
            picture
                .raps
                .push(sources.bind(None, 0..picture.slices.len()));
        }
        let mut start = 0;
        for (region, group) in super::subpicture_groups(&picture.slices).enumerate() {
            let end = start + group.len();
            if let Some(id) = group[0].sh_subpic_id
                && let Some(sources) = self.sources.get(&(layer, Some(id)))
            {
                if picture.header.temporal_id() != 0
                    || group
                        .iter()
                        .any(|s| s.nal_unit_type != VvcNaluType::TrailNut)
                {
                    return Err((sources.first(), Self::error()));
                }
                picture.raps.push(sources.bind(Some(region), start..end));
            }
            start = end;
        }
        Ok(())
    }

    fn error() -> VvcCodecError {
        VvcCodecError::picture("DRAP or EDRAP requires TRAIL at temporal ID zero")
    }
}

pub(in crate::access) struct AuSei<'a> {
    nesting: CvsNesting,
    first_irap: u64,
    targets: PictureTargets,
    regions: regions::RegionBounds,
    packed: packed::Pending<'a>,
    depth: depth::Updates,
    same_timing: bool,
    timing: timing::AuTiming<'a>,
    layers: u64,
    single: u64,
    pending: Option<Pending<'a>>,
    text: text::Pending,
    transforms: transforms::Pending,
    processing: processing::Pending,
    neural: neural::Pending,
    face: face::Pending,
    content: Content,
    pub(in crate::access) drap: DrapTargets,
}

pub(in crate::access) struct CheckedSei {
    pub nesting: CvsNesting,
    pub drap: DrapTargets,
    pub targets: PictureTargets,
    pub regions: regions::RegionBounds,
    pub packed: packed::Bounds,
}

// H.266 D.12.2 and H.274 §§8.5.2, 8.30.3.1. Unwrapped messages
// also have an implicit single-stage application to the decoded picture.
// Missing VUI colour fields can be supplied externally.
fn check_grain(
    pictures: &BpPictures<'_>,
    mut layers: u64,
    depths: [Option<u8>; 3],
) -> VvcCodecResult<()> {
    while layers != 0 {
        let layer = layers.trailing_zeros() as u8;
        layers &= layers - 1;
        let Some((chroma, depth)) = pictures.sample_format(layer) else {
            continue;
        };
        if chroma == VvcChromaFormat::Monochrome && (depths[1].is_some() || depths[2].is_some()) {
            return Err(VvcCodecError::picture(
                "film grain inherits a monochrome input but models chroma",
            ));
        }
        if depths.into_iter().flatten().any(|min| min > depth) {
            return Err(VvcCodecError::picture(
                "film grain coefficient exceeds inherited bit depth",
            ));
        }
    }
    Ok(())
}

impl<'a> AuSei<'a> {
    /// D.2.2 and D.6.2. Without the active SPS we can prove intersections
    /// by ID or whole-layer selection but cannot infer singleton coverage.
    pub(in crate::access) fn new(
        layers: u64,
        single: u64,
        same_timing: bool,
        map: &'a TimingOls,
    ) -> Self {
        Self::for_source(layers, single, same_timing, map, Some(layers))
    }

    // A caller with only the entire stream's header survey can supply
    // candidate layers for layer targets but must not infer CVS membership.
    pub(in crate::access) fn for_source(
        layers: u64,
        single: u64,
        same_timing: bool,
        map: &'a TimingOls,
        cvs_layers: Option<u64>,
    ) -> Self {
        Self {
            same_timing,
            nesting: CvsNesting::default(),
            first_irap: 0,
            targets: PictureTargets::default(),
            regions: regions::RegionBounds::default(),
            packed: packed::Pending::default(),
            depth: depth::Updates::default(),
            timing: timing::AuTiming::new(map, cvs_layers, single),
            layers,
            single,
            pending: None,
            text: text::Pending::default(),
            transforms: transforms::Pending::default(),
            processing: processing::Pending::default(),
            neural: neural::Pending::default(),
            face: face::Pending::default(),
            content: Content::default(),
            drap: DrapTargets::default(),
        }
    }

    pub(in crate::access) fn with_buffering(
        mut self,
        cvs: &'a mut CvsBuffering,
        start: bool,
        limits: BpLimits,
    ) -> Self {
        self.timing.bind(cvs, start, limits);
        self
    }

    pub(in crate::access) fn with_pictures(
        mut self,
        mut pictures: BpPictures<'a>,
        point: Option<crate::access::VvcOperatingPoint>,
        projected: bool,
    ) -> Self {
        self.processing.projected = projected;
        self.neural.projected = projected;
        self.face.projected = projected;
        self.timing.selected = point;
        pictures.select(self.timing.map, self.layers, point);
        self.timing.pictures = Some(pictures);
        self
    }

    pub(in crate::access) fn with_max_ctbs(mut self, max_ctbs: u64) -> Self {
        self.timing.max_ctbs = max_ctbs;
        self
    }

    pub(in crate::access) fn finish<T>(
        mut self,
        units: &[(VvcNalUnit, T)],
    ) -> Result<CheckedSei, (&T, VvcCodecError)> {
        if let Err((i, error)) = self.drap.check_whole() {
            // Sources address the committed order. On failure map back
            // through discarded NALs to the actual physical SEI.
            let (_, tag) = units
                .iter()
                .filter(|(n, _)| !n.must_discard())
                .nth(i)
                .expect("SEI source in AU");
            return Err((tag, error));
        }
        if let Some(pictures) = &self.timing.pictures
            && let Err((nal, error)) = pictures.check_display()
        {
            // Report the original FFI even when PT came later. Identity
            // distinguishes identical messages in different wrappers.
            let (_, tag) = units
                .iter()
                .find(|(unit, _)| std::ptr::eq(nal, unit))
                .expect("borrowed SEI in AU");
            return Err((tag, error));
        }
        self.targets.hrd = std::mem::take(&mut self.timing.signal);
        self.targets.output_periods = self
            .timing
            .pictures
            .as_ref()
            .and_then(BpPictures::output_periods);
        let packed = self
            .check_packed(units)
            .map_err(|(raw, e)| (&units[raw].1, e))?;
        self.check_face(self.targets.lighting.starts)
            .map_err(|(raw, e)| (&units[raw].1, e))?;
        self.check_neural(self.targets.packing.layers)
            .map_err(|(raw, e)| (&units[raw].1, e))?;
        self.check_processing(self.targets.packing.layers)
            .map_err(|(raw, e)| (&units[raw].1, e))?;
        self.timing.finish().map_err(|(layer, error)| {
            let (_, tag) = units
                .iter()
                .find(|(n, _)| {
                    !n.must_discard()
                        && n.header().nal_unit_type.is_vcl()
                        && n.header().nuh_layer_id == layer
                })
                .expect("picture has VCL");
            (tag, error)
        })?;
        self.nesting
            .transfer
            .finish(self.first_irap, self.targets.lighting.starts);
        self.targets.lighting.active = self.nesting.transfer.lighting.clone();
        self.targets.exposure = self.nesting.transfer.shutter.clone();
        self.targets.preferred = self.nesting.transfer.active.clone();
        self.targets.text = self.text.finish();
        self.targets.transforms = self.transforms.finish();
        Ok(CheckedSei {
            nesting: self.nesting,
            drap: self.drap,
            targets: self.targets,
            regions: self.regions,
            packed,
        })
    }

    pub(in crate::access) fn observe_vcl(&mut self, h: crate::VvcNaluHeader, delayed_gdr: bool) {
        if h.nal_unit_type != VvcNaluType::TrailNut || h.temporal_id() != 0 {
            self.drap.ineligible |= bit(h.nuh_layer_id);
        }
        self.neural.vcl |= bit(h.nuh_layer_id);
        self.packed.vcl(h.nuh_layer_id);
        self.timing.vcl(h, delayed_gdr);
    }

    #[cfg(test)]
    pub(in crate::access) fn observe(
        &mut self,
        nal: &'a VvcNalUnit,
    ) -> VvcCodecResult<Option<VvcTimingContext>> {
        self.observe_fields(nal, (0, 0), |_, _| {})
    }

    /// Retain both the physical and post-discard NAL positions.
    /// Do not infer the missing parts of a subpicture-scoped message.
    pub(in crate::access) fn observe_fields(
        &mut self,
        nal: &'a VvcNalUnit,
        (raw, index): (usize, usize),
        mut field: impl FnMut(u64, VvcFieldInfo),
    ) -> VvcCodecResult<Option<VvcTimingContext>> {
        let VvcSyntax::Sei(messages) = nal.syntax() else {
            return Ok(None);
        };
        messages.validate_composition(self.same_timing)?;
        self.nesting.check(
            messages,
            nal.header().nuh_layer_id.get(),
            self.timing.map,
            self.layers & !self.single,
            &mut self.content,
        )?;
        let mut bytes = None;
        let timing = self.timing.observe(
            index,
            nal,
            messages,
            self.same_timing,
            &mut self.content,
            &mut bytes,
        )?;
        self.observe_signed(nal, messages, raw, index)?;
        self.observe_face(nal, messages, raw, index, &mut bytes)?;
        self.observe_processing(nal, messages, raw, index, &mut bytes)?;
        self.observe_neural(nal, messages, raw, index, &mut bytes)?;
        for (header, offset, mask, ids) in messages.layer_payloads(nal.header().nuh_layer_id.get())
        {
            let mut layers = mask & self.layers;
            // D.2.2 excludes CTI from blanket equality. H.274 §8.26.2
            // compares only equal IDs on intersecting picture targets.
            let transform = if header.kind == codec_h26x::VvcColourTransformInfo::PAYLOAD_TYPE {
                let Some(update) = messages.colour_transform_at(offset) else {
                    continue;
                };
                layers &= self
                    .transforms
                    .layers(self.timing.pictures.as_ref(), self.targets.packing.layers);
                Some(update)
            } else {
                None
            };
            // D.2.2 permits different descriptions on the same target.
            // §8.35.2 only compares specific purpose/ID pairs across a CLVS.
            let text = if header.kind == codec_h26x::VvcTextDescriptionInfo::PAYLOAD_TYPE {
                layers &= self.targets.packing.layers;
                let Some(signal) = messages
                    .text_description_at(header, offset)
                    .map(|d| d.signal())
                    .filter(|s| !s.ignored())
                else {
                    continue;
                };
                Some(signal)
            } else {
                None
            };
            let pri = if header.kind == codec_h26x::VvcPackedRegionsInfo::PAYLOAD_TYPE {
                // Reserved layer codes discard the whole message (D.12.20).
                let Some(update) = messages.packed_regions_at(header, offset) else {
                    continue;
                };
                Some(update)
            } else {
                None
            };
            let transform_id = transform.map(|(id, _)| id);
            if layers == 0 && pri.is_none() {
                continue;
            }
            let whole = if ids.is_empty() {
                layers
            } else {
                layers & self.single
            };
            if let Some(info) = messages.frame_field_at(header, offset)
                && let Some(pictures) = &mut self.timing.pictures
            {
                pictures.frame_field(layers, whole, info, nal)?;
                self.targets
                    .frame_field(layers, whole, info.ffi_duplicate_flag);
                if whole != 0
                    && let VvcPictureStructure::Field(info) = info.structure
                {
                    field(whole, info);
                }
            }
            // Compare all logical payload bytes across AUs, including
            // extensions. A one-byte ATC is already its own identity.
            let alternative = messages.alternative_transfer_at(header, offset);
            let shutter = messages.shutter_interval_at(header, offset);
            let extended = alternative.is_some() && header.size > 1;
            let lighting = messages
                .mastering_display_at(header, offset)
                .map(Declaration::Mastering)
                .or_else(|| {
                    messages
                        .content_light_at(header, offset)
                        .map(Declaration::Content)
                })
                .or_else(|| {
                    messages
                        .ambient_viewing_at(header, offset)
                        .map(Declaration::Ambient)
                });
            let needs_identity = extended
                || shutter.is_some()
                || lighting.is_some()
                || text.is_some()
                || pri.is_some();
            if let Some(first) = self.pending.take() {
                let first_rbsp = rbsp(first.nal);
                self.content.add(
                    first.header.kind,
                    payload(&first_rbsp, first.header, first.offset)?,
                    first.layers,
                    self.single,
                    first.ids,
                    first.transform_id,
                )?;
                if std::ptr::eq(first.nal, nal) {
                    bytes = Some(first_rbsp);
                }
            } else if bytes.is_none() && self.content.targets.is_empty() && !needs_identity {
                self.pending = Some(Pending {
                    nal,
                    header,
                    offset,
                    layers,
                    ids,
                    transform_id,
                });
            }
            let source = Source {
                raw,
                kept: index,
                offset,
            };
            if let Some(signal) = text {
                use codec_h26x::VvcTextPurpose::{Encoder, TagUri};
                self.content.charge_layers(layers, self.single, ids)?;
                let data = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)?;
                if let (purpose @ (TagUri | Encoder), Some(id)) = (signal.purpose, signal.id) {
                    self.nesting.transfer.observe(
                        layers,
                        whole,
                        ids,
                        transfer::Update::Text(purpose, id, data.clone()),
                    )?;
                }
                let identity = self.content.intern(header.kind, data);
                self.text.insert(layers, whole, source, signal, identity);
                continue;
            }
            if self.pending.is_none() {
                let data = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)?;
                let identity =
                    self.content
                        .add(header.kind, data, layers, self.single, ids, transform_id)?;
                if let Some(update) = pri {
                    // Charge even a target outside this CVS. The PU rules
                    // compare declarations independently of target coverage.
                    if layers == 0 {
                        self.content.charge(1)?;
                    }
                    self.packed.observe(packed::Message {
                        source,
                        header,
                        identity,
                        layers,
                        whole,
                        update,
                    });
                    continue;
                }
            }
            // Content::add has bounded expansion. A lone pending message
            // has at most 56 assigned layers and 1000 subpicture IDs.
            if let Some(info) = messages.parameter_sets_inclusion_at(header, offset) {
                self.targets.inclusion.insert(layers, whole, source, info);
            }
            if let Some(info) = messages.dependent_rap_at(header, offset) {
                self.drap.insert(layers, whole, ids, index, info);
            }
            if let Some(update) = transform {
                self.transforms.insert(layers, whole, source, update);
                continue;
            }
            if let Some((kind, _)) = messages.omnidirectional_at(header, offset) {
                let present = layers & self.targets.packing.layers;
                if present != 0 {
                    if let Some(projection) = omni::Projection::of(kind) {
                        self.nesting.transfer.observe(
                            present,
                            whole,
                            ids,
                            transfer::Update::Projection(projection),
                        )?;
                    }
                    self.targets.add_omni(kind, present, whole, source, header);
                }
            }
            if let Some(packing) = messages.frame_packing_at(header, offset)
                && !packing.ignored()
            {
                let present = layers & self.targets.packing.layers;
                // H.274 §7.3 excludes even cancellation and updates
                // addressing a subpicture in a non-packed CLVS.
                if self
                    .timing
                    .pictures
                    .as_ref()
                    .is_some_and(|p| p.non_packed(present))
                {
                    return Err(VvcCodecError::picture(
                        "frame packing conflicts with non-packed VUI",
                    ));
                }
                if let Some(p) = packing.arrangement {
                    self.nesting.transfer.observe(
                        present,
                        whole,
                        ids,
                        transfer::Update::Packing([
                            p.fp_frame0_self_contained_flag,
                            p.fp_frame1_self_contained_flag,
                        ]),
                    )?;
                }
                self.targets.packing.insert(layers, whole, source, packing);
            }
            if let Some(info) = alternative {
                let raw = extended
                    .then(|| payload(bytes.as_ref().expect("extended ATC"), header, offset))
                    .transpose()?;
                self.nesting.transfer.observe(
                    layers & self.targets.transfer.layers,
                    whole,
                    ids,
                    transfer::Update::Transfer(info, raw),
                )?;
                self.targets.transfer.insert(layers, whole, source, header);
            }
            if let Some(info) = lighting {
                let present = layers & self.targets.lighting.present;
                if present != 0 {
                    let data = payload(bytes.as_ref().expect("lighting payload"), header, offset)?;
                    self.nesting.transfer.observe(
                        present,
                        whole,
                        ids,
                        transfer::Update::Light(info, data),
                    )?;
                    self.targets.lighting.insert(present, whole, source, info);
                }
            }
            if let Some(info) = shutter {
                let present = layers & self.targets.shutter.layers;
                if let Some(pictures) = &self.timing.pictures {
                    pictures.shutter(present, info)?;
                }
                let raw = payload(bytes.as_ref().expect("shutter payload"), header, offset)?;
                self.nesting.transfer.observe(
                    present,
                    whole,
                    ids,
                    transfer::Update::Shutter(info, raw),
                )?;
                self.targets.shutter.insert(layers, whole, source, header);
            }
            if let Some(pictures) = &self.timing.pictures
                && let Some(grain) = messages.film_grain_at(header, offset)
                && grain != VvcFilmGrainSignal::Ignored
            {
                if let VvcFilmGrainSignal::Model {
                    input_depths: Some(depths),
                    ..
                } = grain
                {
                    check_grain(pictures, whole, depths)?;
                }
                self.targets.grain.insert(layers, whole, source, grain);
            }
            if let Some(update) = messages.alpha_channel_at(header, offset) {
                self.targets.alpha.insert(layers, whole, source, update);
            }
            if let Some(update) = messages.phase_indication_at(header, offset) {
                self.targets.phase.insert(layers, whole, source, update);
            }
            if let Some(update) = messages.encoder_optimization_at(header, offset) {
                self.targets.add_optimization(
                    layers,
                    whole,
                    nal.header().nuh_layer_id,
                    source,
                    update,
                );
            }
            if let Some(request) = messages.ai_usage_at(header, offset) {
                self.targets
                    .add_ai_usage(layers, whole, source, request.update());
            }
            if let Some(group) = messages.image_format_at(header, offset) {
                self.targets
                    .add_image_format(layers, whole, source, group.update());
            }
            if let Some(update) = messages.modality_at(header, offset) {
                self.targets.add_modality(layers, whole, source, update);
            }
            if let Some(update) = messages.display_orientation_at(header, offset) {
                self.targets
                    .orientation
                    .insert(layers, whole, source, update);
            }
            if let Some(update) = messages.source_picture_timing_at(header, offset) {
                self.targets
                    .source_timing
                    .insert(layers, whole, source, update);
            }
            if let Some(update) = messages.content_colour_volume_at(header, offset) {
                // Eligibility is resolved against the target's active SPS
                // after the entire AU, including any later ATC, is known.
                self.targets.volume.insert(layers, whole, source, update);
            }
            if let Some(update) = messages.sample_aspect_ratio_at(header, offset) {
                // H.274 §8.17.2 forbids the message itself, including
                // cancellation and updates targeting just one subpicture.
                if self
                    .timing
                    .pictures
                    .as_ref()
                    .is_some_and(|p| p.constant_sar(layers))
                {
                    return Err(VvcCodecError::picture(
                        "SARI conflicts with constant VUI sample aspect ratio",
                    ));
                }
                self.targets
                    .aspect_ratio
                    .insert(layers, whole, source, update);
            }
            if let Some(info) = messages.annotated_regions_at(header, offset) {
                if let Some(summary) = info.summary() {
                    self.regions
                        .observe(&mut self.nesting.region_format, summary, whole, raw)?;
                }
                self.targets.regions.insert(layers, whole, source, header);
            }
            if messages.object_mask_at(header, offset).is_some() {
                self.targets.masks.insert(layers, whole, source, header);
            }
            // An externally delimited, unbound AU supplies no CLVS
            // history or active subpicture counts to carry forward.
            if self.timing.pictures.is_some()
                && let Some(info) = messages.depth_representation_at(header, offset)
            {
                // No association can be carried through a gap between
                // the terminal EOS of a layer and its next CLVSS.
                let active = layers & !self.nesting.ended_layers;
                self.depth.apply(
                    &mut self.nesting.depth,
                    active,
                    whole & active,
                    info,
                    (raw, index, offset),
                );
            }
        }
        Ok(timing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcNaluHeader, VvcNaluType::PrefixSeiNut};
    use wire_codec::ebsp::rbsp_vec_to_ebsp_bytes;

    fn prefix(mut raw: Vec<u8>) -> (VvcNalUnit, ()) {
        raw.push(0x80);
        (
            VvcNalUnit::try_new(
                VvcNaluHeader::new(PrefixSeiNut),
                rbsp_vec_to_ebsp_bytes(raw),
            )
            .unwrap(),
            (),
        )
    }

    #[test]
    fn identity_uses_type_and_all_logical_bytes_not_parsed_values() {
        // Exercise this restriction in isolation. D.2.2 also imposes
        // separate AU-level rules on some differing declarations.
        for (a, b) in [
            (&[0, 0][..], &[1, 0][..]), // EPBs between successive empty records
            (&[145, 0], &[207, 0]),
            (&[147, 2, 18, 0x80], &[147, 2, 18, 0x40]),
            (&[201, 4, 0, 0, 3, 0], &[201, 4, 0, 0, 3, 1]),
        ] {
            let mut tail = vec![42, 3, 0, 0, 1]; // EPB before the final declaration
            tail.extend(a);
            let units = [prefix(a.repeat(4)), prefix(b.repeat(4)), prefix(tail)];
            let mut sei = PuSei::default();
            sei.observe(&units, 0).unwrap();
            assert!(sei.counts.is_none());
            sei.observe(&units, 1).unwrap();
            assert_eq!(sei.counts.as_ref().unwrap().len(), 2);
            assert!(matches!(
                sei.observe(&units, 2),
                Err(VvcCodecError::InvalidPicture { .. })
            ));
        }
    }

    #[test]
    fn budget_counts_constrained_records_across_nals_inclusively() {
        let max = VvcSeiMessages::MAX_PU_PAYLOADS;
        let units = [
            prefix(
                (0..max - 1)
                    .flat_map(|i| {
                        let [hi, lo] = (i as u16).to_be_bytes();
                        [201, 2, hi, lo]
                    })
                    .collect(),
            ),
            prefix(vec![201, 2, 0xff, 0xff]),
            prefix([130, 1, 0x80].repeat(5)),
            prefix(vec![201, 2, 0xff, 0xff]),
        ];
        let mut sei = PuSei::default();
        for i in 0..3 {
            sei.observe(&units, i).unwrap();
        }
        assert_eq!(sei.counts.as_ref().unwrap().len(), max);
        assert!(matches!(sei.observe(&units, 3), Err(VvcCodecError::Wire(
            WireCodecError::LengthOverflow { value, max: limit }
        )) if value == max + 1 && limit == max));
    }

    #[test]
    fn au_content_bounds_expanded_targets_and_shares_one_exact_value() {
        let mut content = Content::default();
        let ids: Vec<u16> = (0..64).collect();
        let layers = u64::from(u32::MAX);
        for _ in 0..32 {
            content
                .add(147, Bytes::from_static(&[18]), layers, 0, &ids, None)
                .unwrap();
        }
        assert_eq!(content.work, MAX_AU_TARGETS);
        assert_eq!(content.values.len(), 1);
        assert_eq!(content.targets.len(), 32);
        assert!(matches!(
            content.add(147,Bytes::from_static(&[18]),1,1,&ids,None),
            Err(VvcCodecError::Wire(WireCodecError::LengthOverflow{value,max}))
              if value==MAX_AU_TARGETS+1 && max==MAX_AU_TARGETS
        ));
    }
}
