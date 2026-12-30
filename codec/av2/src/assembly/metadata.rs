//! AV2 §§6.16, 7.3.3–7.3.7. Keep the physical metadata unit, its
//! layer-dependent lifetime and the picture that uses it distinct.
use super::{
    Av2AssemblyError as Problem, Av2CodedFrame, Av2LocatedObu,
    config::{self, Origin, Parameter},
};
use crate::{
    content::{Av2ScanType, Av2TimingInfo},
    errors::{Av2CodecError, Av2CodecResult},
    metadata::{
        Av2HdrCll, Av2HdrMdcv, Av2MetadataLayer as Layer, Av2MetadataPayload as Payload,
        Av2MetadataPersistence as Persistence, Av2MetadataType as Kind, Av2MetadataUnit,
        Av2ResolvedTimecode, Av2TemporalPointInfo, Av2Timecode,
    },
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, GLOBAL_XLAYER_ID},
    seq::{Av2SequenceHeader, MAX_NUM_MLAYERS, MAX_NUM_TLAYERS},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    ops::Range,
    sync::Arc,
};

/// A single unit within its original, possibly shared, short or grouped OBU.
/// A copied payload range always refers to the input address space of this
/// declaration, including when the declaration came from a configuration box.
#[derive(Debug, Clone)]
pub struct Av2MetadataSource {
    parameter: Parameter,
    index: u16,
    inherited: bool,
}

impl Av2MetadataSource {
    pub fn obu(&self) -> &Av2Obu {
        &self.parameter.obu
    }

    /// Original offset of the Annex B length prefix.
    pub fn offset(&self) -> usize {
        self.parameter.offset
    }

    pub fn is_external(&self) -> bool {
        self.parameter.origin == Origin::External
    }

    /// Zero for the short form.
    pub fn unit_index(&self) -> usize {
        usize::from(self.index)
    }

    pub fn unit(&self) -> &Av2MetadataUnit {
        &self.obu().metadata().expect("metadata OBU").units[self.unit_index()]
    }

    /// Absolute payload byte interval, excluding the header and trailing bits.
    /// Cancelled units have no payload.
    pub fn payload_range(&self) -> Option<Range<usize>> {
        let range = self.unit().payload.as_ref()?;
        let start = self.offset() + (self.obu().encoded_len() - self.obu().payload().len());
        Some(start + range.start as usize..start + range.end as usize)
    }

    /// True for HDR metadata inherited through another embedded layer's
    /// colour description (§§6.16.5–6). Explicit layer maps are direct.
    pub fn is_inherited(&self) -> bool {
        self.inherited
    }

    fn persistence(&self) -> Persistence {
        self.unit().muh_persistence_idc.expect("live metadata")
    }

    fn error(&self, field: &'static str) -> Av2CodecError {
        Av2CodecError::invalid(field, self.unit().metadata_type.as_u32()).at_frame(self.offset())
    }
}

impl Av2CodedFrame {
    /// Applicable units in metadata-type order. Multiple entries for one
    /// type form an ordered update sequence under enhanced persistence.
    /// One picture can also have several hashes (whole image, per plane,
    /// with and without grain).
    pub fn metadata(&self) -> &[Av2MetadataSource] {
        &self.metadata.active
    }

    /// Direct declarations and cancellations in decoding order, including
    /// ones superseded later in the same frame. Unselected layers are omitted.
    pub fn metadata_updates(&self) -> &[Av2MetadataSource] {
        &self.metadata.updates
    }

    /// §6.16.11. Active temporal points for this output instruction, in
    /// update order. A SEF has its own presentation, and an implicit picture
    /// keeps its declarations until release. A hidden frame has no such time.
    pub fn temporal_points(
        &self,
    ) -> impl Iterator<Item = (&Av2MetadataSource, &Av2TemporalPointInfo)> {
        let active = if self.has_output() {
            self.metadata()
        } else {
            &[]
        };
        active
            .iter()
            .filter_map(|source| match source.unit().syntax()? {
                Payload::TemporalPointInfo(point) => Some((source, point)),
                _ => None,
            })
    }

    /// §§6.4.12, 7.3.8.11. The display clock resolved for this embedded
    /// layer. Do not infer DispCT from an external sample clock.
    pub fn display_timing(&self) -> Option<Av2TimingInfo> {
        self.config().content_interpretation()?.timing_info
    }

    /// §§6.16.11, E.5.7. Check every active point against the exact
    /// elapsed presentation time in caller ticks of tick_num/tick_den
    /// seconds. Pass None for an unproven interval. Missing DispCT or
    /// arithmetic overflow also returns the first unverifiable source.
    pub fn temporal_point_conflict(
        &self,
        elapsed_ticks: Option<u128>,
        tick_num: NonZeroU32,
        tick_den: NonZeroU32,
    ) -> Option<&Av2MetadataSource> {
        self.temporal_points().find_map(|(source, point)| {
            let matches = self.display_timing().is_some_and(|ci| {
                let scale = u128::from(tick_num.get()) * u128::from(ci.time_scale.get());
                let declared = u128::from(point.frame_presentation_time)
                    * u128::from(ci.num_units_in_display_tick.get())
                    * u128::from(tick_den.get());
                elapsed_ticks.and_then(|n| n.checked_mul(scale)) == Some(declared)
            });
            (!matches).then_some(source)
        })
    }

    /// The final selected clock timestamp, after decoding-order inheritance.
    pub fn timecode(&self) -> Option<Av2ResolvedTimecode> {
        self.metadata.clock.as_ref().map(|c| c.value)
    }

    /// Physical declarations of hours, minutes and seconds in that order.
    /// They can be different from the timecode carrying n_frames.
    pub fn timecode_sources(&self) -> Option<&[Av2MetadataSource; 3]> {
        self.metadata.clock.as_ref().map(|c| &c.fields)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct FrameMetadata {
    active: Vec<Av2MetadataSource>,
    updates: Vec<Av2MetadataSource>,
    clock: Option<Arc<DecodedClock>>,
    pub(super) output: OutputTimes,
    pub(super) requires_prior: bool,
    pub(super) heap_bytes: usize,
}

#[derive(Debug, Clone)]
struct DecodedClock {
    value: Av2ResolvedTimecode,
    fields: [Av2MetadataSource; 3],
    generations: [u64; 3],
}

impl DecodedClock {
    fn resolve(
        source: &Av2MetadataSource,
        value: &Av2Timecode,
        previous: Option<&Self>,
        timing: Option<crate::content::Av2TimingInfo>,
        generation: u64,
    ) -> Av2CodecResult<Arc<Self>> {
        let resolved = value
            .resolve(previous.map(|p| p.value), timing)
            .map_err(|e| e.at_frame(source.offset()))?;
        let present = [value.hours_value, value.minutes_value, value.seconds_value];
        let fields = std::array::from_fn(|i| {
            if present[i].is_some() {
                source.clone()
            } else {
                previous.expect("resolved clock fields").fields[i].clone()
            }
        });
        let generations = std::array::from_fn(|i| {
            if present[i].is_some() {
                generation
            } else {
                previous.expect("resolved clock fields").generations[i]
            }
        });
        Ok(Arc::new(Self {
            value: resolved,
            fields,
            generations,
        }))
    }
}

#[derive(Debug, Clone, Copy)]
struct Stamp {
    value: Av2ResolvedTimecode,
    offset: usize,
}

/// Internal pairs are checked at reception. Only the two endpoints have
/// to remain with a pending implicit picture until its output position.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct OutputTimes {
    first: Option<Stamp>,
    last: Option<Av2ResolvedTimecode>,
}

impl OutputTimes {
    fn push(&mut self, value: Av2ResolvedTimecode, offset: usize) -> Av2CodecResult<()> {
        value
            .validate_output(self.last)
            .map_err(|e| e.at_frame(offset))?;
        self.first.get_or_insert(Stamp { value, offset });
        self.last = Some(value);
        Ok(())
    }

    pub(super) fn emit(self, previous: &mut Option<Av2ResolvedTimecode>) -> Av2CodecResult<()> {
        if let Some(first) = self.first {
            first
                .value
                .validate_output(*previous)
                .map_err(|e| e.at_frame(first.offset))?;
            *previous = self.last;
        }
        Ok(())
    }
}

fn supported(unit: &Av2MetadataUnit, global: bool) -> bool {
    unit.is_cancelled()
        || (!matches!(unit.metadata_type, Kind::Reserved(_))
            && matches!(
                unit.muh_persistence_idc,
                Some(
                    Persistence::Global
                        | Persistence::Basic
                        | Persistence::Enhanced
                        | Persistence::None
                )
            )
            && match unit.muh_layer_idc {
                Some(Layer::Global | Layer::Values) => true,
                Some(Layer::Current) => !global,
                _ => false,
            })
}

/// §7.3.7 has a global prefix only. Layer-unspecified declarations require
/// external targeting information which this input interface does not carry.
pub(super) fn external(obu: &Av2Obu) -> bool {
    obu.header().xlayer_id() == GLOBAL_XLAYER_ID
        && obu.metadata().is_some_and(|m| {
            !m.metadata_is_suffix
                && (m.cancellations_only() || m.units.iter().all(|u| supported(u, true)))
        })
}

pub(super) fn unresolved(obu: &Av2Obu) -> bool {
    obu.metadata().is_some_and(|m| {
        m.units
            .iter()
            .any(|u| !supported(u, obu.header().xlayer_id() == GLOBAL_XLAYER_ID))
    })
}

/// One bit per selected (M,T) pair. Replacing a value on a higher
/// temporal layer must preserve lower temporal layers' definitions.
fn bit(m: u8, t: u8) -> u32 {
    1 << (u32::from(m) * MAX_NUM_TLAYERS + u32::from(t))
}

fn selected_layers(unit: &Av2MetadataUnit, header: Av2ObuHeader, x: u8) -> u8 {
    match unit.muh_layer_idc {
        Some(Layer::Current) => 1 << header.mlayer_id(),
        Some(Layer::Global) => u8::MAX,
        Some(Layer::Values) => {
            let index = if let Some(mask) = unit.muh_xlayer_map {
                if mask & (1 << x) == 0 {
                    return 0;
                }
                (mask & ((1 << x) - 1)).count_ones() as usize
            } else {
                0
            };
            unit.muh_mlayer_map[index]
        }
        _ => 0,
    }
}

fn targets(source: &Av2MetadataSource, seq: &Av2SequenceHeader, x: u8) -> u32 {
    let unit = source.unit();
    let h = source.obu().header();
    let layers = selected_layers(unit, h, x);
    let k = h.mlayer_id();
    let mut mask = 0;
    for m in 0..=seq.prefix.max_mlayer_id {
        if layers & (1 << m) == 0 {
            continue;
        }
        if source.persistence() == Persistence::None {
            // The actual temporal id is fixed by the addressed picture.
            // A global prefix itself always carries T=0.
            mask |= row(m);
            continue;
        }
        // §6.16.3. Global signalling directly addresses each layer.
        // Only explicit persistence from K to M needs an embedded-layer
        // dependency. MLayerDependencyMap[K][K] can legitimately be zero.
        if m != k
            && unit.muh_layer_idc == Some(Layer::Values)
            && seq.embedded_dependencies(m) & (1 << k) == 0
        {
            continue;
        }
        for t in 0..=seq.prefix.max_tlayer_id {
            if seq.temporal_dependencies(m, t) & (1 << h.tlayer_id()) != 0 {
                mask |= bit(m, t);
            }
        }
    }
    mask
}

/// Grouped units retain one physical record. Charge it once, including
/// unselected siblings: their syntax and full payload remain reachable.
/// Source handles are charged separately for each retaining picture.
#[derive(Default)]
pub(super) struct Budget {
    records: BTreeSet<usize>,
    units: usize,
    bytes: usize,
}

impl Budget {
    pub(super) fn retain(&mut self, p: &Parameter) -> Av2CodecResult<()> {
        if !self.records.insert(Arc::as_ptr(p).addr()) {
            return Ok(());
        }
        let count = p.obu.metadata().expect("metadata OBU").units.len();
        let bytes = config::charge(p);
        if count > Av2ObuStream::MAX_METADATA_UNITS - self.units
            || bytes > Av2ObuStream::MAX_METADATA_HEAP_BYTES - self.bytes
        {
            return Err(Problem::UnitLimit.at(p.offset));
        }
        self.units += count;
        self.bytes += bytes;
        Ok(())
    }

    fn finish_frame(&mut self, frame: &mut FrameMetadata) -> Av2CodecResult<()> {
        let before = self.bytes;
        for source in frame
            .active
            .iter()
            .chain(&frame.updates)
            .chain(frame.clock.iter().flat_map(|v| &v.fields))
        {
            self.retain(&source.parameter)?;
        }
        frame.heap_bytes = self.bytes - before
            + (frame.active.capacity() + frame.updates.capacity()) * size_of::<Av2MetadataSource>()
            + usize::from(frame.clock.is_some())
                * (size_of::<DecodedClock>() + 2 * size_of::<usize>());
        Ok(())
    }
}

pub(super) fn capture(record: &Av2LocatedObu) -> Parameter {
    config::snapshot(record, Origin::InBand)
}

#[derive(Debug, Clone)]
struct Binding {
    source: Av2MetadataSource,
    targets: u32,
    generation: u64,
    pending: u8,
    clocks: Vec<(u8, Arc<DecodedClock>)>,
}

impl Binding {
    fn global(&self) -> bool {
        self.source.persistence() == Persistence::Global
    }

    // §6.16.3 distinguishes a global target from global persistence.
    // All M layers can receive a global declaration in this TU, but
    // persistence beyond K requires explicit M bits in LAYER_VALUES.
    fn persistent_targets(&self) -> u32 {
        if self.source.persistence() == Persistence::None {
            0
        } else if self.source.unit().muh_layer_idc == Some(Layer::Global) {
            self.targets & row(self.source.obu().header().mlayer_id())
        } else {
            self.targets
        }
    }

    fn expires_at(&self, m: u8) -> bool {
        self.targets & !self.persistent_targets() & row(m) != 0
    }
}

#[derive(Debug, Clone, Default)]
struct History {
    // One ordered chain per known metadata type. Reserved types are not
    // inserted, so the map is bounded by Table 6.17, independently of IDs.
    active: BTreeMap<u32, Vec<Binding>>,
    cll: [Option<Av2HdrCll>; MAX_NUM_MLAYERS as usize],
    mdcv: [Option<Av2HdrMdcv>; MAX_NUM_MLAYERS as usize],
    scan: Option<Av2ScanType>,
    decoded: [Option<Arc<DecodedClock>>; MAX_NUM_MLAYERS as usize],
}

/// State of one extended layer. Leading pictures start with the regular
/// state. Only a write creates a separate bank of declarations.
#[derive(Debug, Clone, Default)]
pub(super) struct LayerMetadata {
    history: Option<Arc<History>>,
    seen: u8,
    generation: u64,
}

fn row(m: u8) -> u32 {
    ((1 << MAX_NUM_TLAYERS) - 1) << (u32::from(m) * MAX_NUM_TLAYERS)
}

fn check_hdr<T: Copy + Eq>(values: &mut [Option<T>], seen: u8, mask: u32, value: T) -> bool {
    for (m, initial) in values.iter_mut().enumerate() {
        if mask & row(m as u8) != 0 {
            if initial.map_or(seen & (1 << m) != 0, |old| old != value) {
                return false;
            }
            *initial = Some(value);
        }
    }
    true
}

impl History {
    fn check_sequence(
        &mut self,
        source: &Av2MetadataSource,
        seen: u8,
        mask: u32,
    ) -> Av2CodecResult<()> {
        match source.unit().syntax() {
            Some(Payload::HdrCll(v)) if !check_hdr(&mut self.cll, seen, mask, *v) => {
                Err(source.error("metadata_hdr_cll"))
            }
            Some(Payload::HdrMdcv(v)) if !check_hdr(&mut self.mdcv, seen, mask, *v) => {
                Err(source.error("metadata_hdr_mdcv"))
            }
            Some(Payload::ScanType(v)) => {
                let required = v.mps_pic_struct_type.required_scan_type();
                if self
                    .scan
                    .replace(required)
                    .is_some_and(|old| old != required)
                {
                    return Err(source.error("mps_pic_struct_type"));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn observe(
        clocks: &mut [Option<Arc<DecodedClock>>],
        source: &Av2MetadataSource,
        frame: &mut Av2CodedFrame,
        generation: u64,
    ) -> Av2CodecResult<Option<Arc<DecodedClock>>> {
        let m = usize::from(frame.header().mlayer_id());
        let content = frame
            .config()
            .content_interpretation()
            .copied()
            .unwrap_or_default();
        match source.unit().syntax() {
            Some(Payload::Timecode(v)) => {
                let decoded = DecodedClock::resolve(
                    source,
                    v,
                    clocks[m].as_deref(),
                    content.timing_info,
                    generation,
                )?;
                if decoded
                    .fields
                    .iter()
                    .zip(decoded.generations)
                    .any(|(field, origin)| !field.is_external() && origin != generation)
                {
                    frame.metadata.requires_prior = true;
                }
                frame.metadata.output.push(decoded.value, source.offset())?;
                clocks[m] = Some(decoded.clone());
                return Ok(Some(decoded));
            }
            Some(Payload::ScanType(v)) => {
                v.validate(&content)
                    .map_err(|e| e.at_frame(source.offset()))?;
            }
            _ => {}
        }
        Ok(None)
    }

    fn cancel(&mut self, kind: Kind) {
        if let Some(chain) = self.active.get_mut(&kind.as_u32()) {
            chain.retain(Binding::global);
        }
    }

    fn store(&mut self, entry: Binding) {
        let key = entry.source.unit().metadata_type.as_u32();
        let chain = self.active.entry(key).or_default();
        // A temporary or basic replacement may shadow global metadata, but
        // only a subsequent global declaration can terminate its lifetime.
        // Enhanced updates retain their base and all ordered deltas.
        if matches!(
            entry.source.persistence(),
            Persistence::Global | Persistence::Basic
        ) {
            let persistent = entry.persistent_targets();
            chain.retain_mut(|old| {
                if !old.global() || entry.global() {
                    old.targets &= !persistent;
                }
                old.targets != 0
            });
        }
        chain.push(entry);
    }
}

impl LayerMetadata {
    pub(super) fn parameters(&self) -> impl Iterator<Item = &Parameter> {
        self.history.iter().flat_map(|history| {
            let stored = history.active.values().flatten();
            stored.clone().map(|b| &b.source.parameter).chain(
                stored
                    .flat_map(|b| b.clocks.iter().map(|(_, c)| c))
                    .chain(history.decoded.iter().flatten())
                    .flat_map(|clock| clock.fields.iter().map(|s| &s.parameter)),
            )
        })
    }

    pub(super) fn started(&self) -> bool {
        self.seen != 0
    }

    pub(super) fn has_active(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(|h| h.active.values().any(|v| !v.is_empty()))
    }

    fn history_mut(&mut self) -> &mut History {
        Arc::make_mut(self.history.get_or_insert_with(Arc::default))
    }

    /// The global prefix may address an already active X layer skipped
    /// by this TU. Persist its declarations without creating a picture.
    pub(super) fn receive(
        &mut self,
        records: impl Iterator<Item = Parameter>,
        seq: &Av2SequenceHeader,
        x: u8,
        mut frame: Option<&mut Av2CodedFrame>,
    ) -> Av2CodecResult<()> {
        for p in records {
            let header = p.obu.header();
            let global = header.xlayer_id() == GLOBAL_XLAYER_ID;
            for (i, unit) in p.obu.metadata().expect("metadata").units.iter().enumerate() {
                if !supported(unit, global) {
                    continue;
                }
                let source = Av2MetadataSource {
                    parameter: p.clone(),
                    index: i as u16,
                    inherited: false,
                };
                if unit.is_cancelled() {
                    if self.history.is_some() {
                        self.history_mut().cancel(unit.metadata_type);
                    }
                    if let Some(current) = frame.as_deref_mut() {
                        current.metadata.updates.push(source);
                    }
                    continue;
                }
                let mask = targets(&source, seq, x);
                if mask == 0 || (frame.is_none() && source.persistence() == Persistence::None) {
                    continue;
                }
                let seen = self.seen;
                let generation = self.generation;
                let history = self.history_mut();
                history.check_sequence(&source, seen, mask)?;
                let mut clocks = Vec::new();
                let mut pending = selected_layers(unit, header, x);
                if let Some(current) = frame.as_deref_mut() {
                    let h = current.header();
                    if mask & bit(h.mlayer_id(), h.tlayer_id()) != 0 {
                        if let Some(clock) =
                            History::observe(&mut history.decoded, &source, current, generation)?
                        {
                            clocks.push((h.mlayer_id(), clock));
                        }
                        pending &= !(1 << h.mlayer_id());
                        current.metadata.updates.push(source.clone());
                    }
                }
                history.store(Binding {
                    source,
                    targets: mask,
                    generation,
                    pending,
                    clocks,
                });
            }
        }
        Ok(())
    }

    pub(super) fn begin(&mut self, offset: usize) -> Av2CodecResult<()> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| Problem::UnitLimit.at(offset))?;
        Ok(())
    }

    /// A lower M layer may have signalled a unit explicitly targeting
    /// this layer. Evaluate inherited clock fields and CI when its picture
    /// is available, before accepting the picture's own declarations.
    pub(super) fn forward(&mut self, frame: &mut Av2CodedFrame) -> Av2CodecResult<()> {
        let Some(history) = &mut self.history else {
            return Ok(());
        };
        let h = frame.header();
        let m = h.mlayer_id();
        let slot = bit(m, h.tlayer_id());
        let pending = |b: &Binding| b.pending & (1 << m) != 0 && b.targets & slot != 0;
        if !history.active.values().flatten().any(pending) {
            return Ok(());
        }
        let history = Arc::make_mut(history);
        for entry in history.active.values_mut().flatten().filter(|e| pending(e)) {
            entry.pending &= !(1 << m);
            if let Some(clock) =
                History::observe(&mut history.decoded, &entry.source, frame, entry.generation)?
            {
                entry.clocks.push((m, clock));
            }
            if self.generation == entry.generation {
                frame.metadata.updates.push(entry.source.clone());
            }
        }
        Ok(())
    }

    pub(super) fn select(
        &mut self,
        frame: &mut Av2CodedFrame,
        budget: &mut Budget,
    ) -> Av2CodecResult<()> {
        let h = frame.header();
        let m = h.mlayer_id();
        let t = h.tlayer_id();
        self.seen |= 1 << m;
        if let Some(history) = &mut self.history {
            let color_layer = frame
                .config()
                .content_obu()
                .filter(|_| frame.config().color().is_some())
                .map(|obu| obu.header().mlayer_id())
                .filter(|&origin| origin != m);
            let mut expire = false;
            for (&kind, chain) in &history.active {
                let mut slot = bit(m, t);
                let mut inherited = false;
                if matches!(Kind::from(kind), Kind::HdrCll | Kind::HdrMdcv)
                    && let Some(origin) = color_layer
                    && !chain.iter().any(|b| b.targets & slot != 0)
                {
                    slot = bit(origin, t);
                    inherited = true;
                }
                // A basic/one-picture declaration shadows an earlier
                // non-cancellable global base. Pure enhanced updates add
                // to whichever base is active, in their signalled order.
                let mut first = None;
                for (index, binding) in chain.iter().enumerate().rev() {
                    if binding.targets & slot == 0
                        || binding.source.persistence() == Persistence::Enhanced
                    {
                        continue;
                    }
                    // §6.16.13 permits different output stages and digest
                    // layouts. Keep all one-picture declarations after the
                    // last replacement. History::cancel already removed any
                    // cancelled units and preserved the global base.
                    if Kind::from(kind) == Kind::DecodedFrameHash
                        && binding.source.persistence() == Persistence::None
                    {
                        first = Some(index);
                        continue;
                    }
                    first.get_or_insert(index);
                    break;
                }
                let first = first.unwrap_or(0);
                for binding in chain[first..].iter().filter(|b| b.targets & slot != 0) {
                    let mut source = binding.source.clone();
                    source.inherited = inherited;
                    frame.metadata.requires_prior |=
                        !source.is_external() && binding.generation != self.generation;
                    if let Some((_, clock)) = binding.clocks.iter().find(|(layer, _)| *layer == m) {
                        frame.metadata.clock = Some(clock.clone());
                    }
                    if let Some(Payload::ScanType(v)) = source.unit().syntax() {
                        let content = frame
                            .config()
                            .content_interpretation()
                            .copied()
                            .unwrap_or_default();
                        v.validate(&content)
                            .map_err(|e| e.at_frame(source.offset()))?;
                    }
                    expire |= binding.expires_at(m);
                    frame.metadata.active.push(source);
                }
            }
            if expire {
                for chain in Arc::make_mut(history).active.values_mut() {
                    // Only the layer of the actual picture has encountered
                    // this one-picture replacement. Keep all other T layers
                    // and any M layers absent from this temporal unit.
                    let slot = bit(m, t);
                    if let Some(last) = chain.iter().rposition(|b| {
                        b.targets & slot != 0
                            && b.expires_at(m)
                            && b.source.persistence() != Persistence::Enhanced
                    }) {
                        for prior in &mut chain[..last] {
                            if !prior.global() {
                                prior.targets &= !slot;
                            }
                        }
                    }
                    chain.retain_mut(|b| {
                        if b.expires_at(m) {
                            b.targets &= !row(m);
                        }
                        b.targets != 0
                    });
                }
            }
        }
        budget.finish_frame(&mut frame.metadata)
    }

    pub(super) fn end(&mut self) {
        if let Some(history) = &mut self.history
            && history
                .active
                .values()
                .flatten()
                .any(|b| b.targets != b.persistent_targets())
        {
            for chain in Arc::make_mut(history).active.values_mut() {
                chain.retain_mut(|b| {
                    b.targets = b.persistent_targets();
                    b.targets != 0
                });
            }
        }
    }
}

/// Comparing every enclosing grouped OBU for every effective unit would
/// make a full enhanced chain quadratic. Check each physical pair once.
#[derive(Default)]
struct Compared(BTreeSet<(usize, usize)>);

impl Compared {
    fn same(&mut self, a: &Av2MetadataSource, b: &Av2MetadataSource) -> bool {
        if a.index != b.index || a.inherited != b.inherited {
            return false;
        }
        let pair = (
            Arc::as_ptr(&a.parameter).addr(),
            Arc::as_ptr(&b.parameter).addr(),
        );
        !self.0.insert(pair) || config::same_parameter(&a.parameter, &b.parameter)
    }
}

impl Av2CodedFrame {
    /// Compare the effective metadata and resolved timecode after remapping
    /// a picture. Source addresses and external versus in-band origins may
    /// change during that operation.
    pub fn same_metadata(&self, other: &Self) -> bool {
        self.metadata.same_selection(&other.metadata)
    }
}

impl FrameMetadata {
    pub(super) fn same_selection(&self, other: &Self) -> bool {
        let mut compared = Compared::default();
        self.clock.as_ref().map(|c| c.value) == other.clock.as_ref().map(|c| c.value)
            && self.active.len() == other.active.len()
            && self
                .active
                .iter()
                .zip(&other.active)
                .all(|(a, b)| compared.same(a, b))
    }
}

impl LayerMetadata {
    pub(super) fn same_state(&self, other: &Self) -> bool {
        if self.seen != other.seen {
            return false;
        }
        match (&self.history, &other.history) {
            (None, None) => return true,
            (Some(a), Some(b)) if Arc::ptr_eq(a, b) => return true,
            _ => {}
        }
        let empty = History::default();
        let a = self.history.as_deref().unwrap_or(&empty);
        let b = other.history.as_deref().unwrap_or(&empty);
        let mut compared = Compared::default();
        let clock = |v: &Option<Arc<DecodedClock>>| v.as_ref().map(|c| c.value);
        let mut left = a.active.values().flatten();
        let mut right = b.active.values().flatten();
        if a.cll != b.cll
            || a.mdcv != b.mdcv
            || a.scan != b.scan
            || !a.decoded.iter().map(clock).eq(b.decoded.iter().map(clock))
        {
            return false;
        }
        loop {
            match (left.next(), right.next()) {
                (None, None) => return true,
                (Some(x), Some(y))
                    if x.targets == y.targets
                        && x.pending == y.pending
                        && x.clocks
                            .iter()
                            .map(|(m, c)| (*m, c.value))
                            .eq(y.clocks.iter().map(|(m, c)| (*m, c.value)))
                        && compared.same(&x.source, &y.source) => {}
                _ => return false,
            }
        }
    }
}
