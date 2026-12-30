//! AV2 §§6.4.1, 7.3.6–8 and 7.4. The sequence header selects an LCR
//! from declarations that precede that header. Later slot reuse cannot
//! silently redirect that reference or change a previously emitted frame.

use std::sync::Arc;

use super::{
    Av2LayerConfigurationRecord as Record, Av2LayerSelection, Av2LayerSource, Av2LcrInterop,
    selection::same_optional,
};
use crate::{
    assembly::{Av2AssemblyError as Problem, Av2CodedFrame, Av2LocatedObu, Av2TemporalAssembler},
    errors::{Av2CodecError, Av2CodecResult},
    frame::{Av2Output, MAX_MFH_NUM, leading},
    msdo::Av2Msdo,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID as GLOBAL},
    seq::{Av2Level, Av2Profile, Av2SequenceHeader, MAX_SEQ_NUM},
};

const NAMESPACES: usize = GLOBAL as usize + 1;
const SLOTS: usize = 1 << 3;

/// Only a touched namespace allocates these fixed-size tables. A scope
/// retains selected declarations, never older banks or chains of updates.
#[derive(Debug, Default, Clone)]
struct Scope {
    msdo: Option<Av2LayerSource>,
    records: [Option<Av2LayerSelection>; SLOTS],
    atlases: [Option<Av2LayerSource>; SLOTS],
    sequences: [Option<Av2LayerSelection>; MAX_SEQ_NUM as usize],
    // A CLK can reference a sequence indirectly. Only external links survive
    // a random access point. In-band links come from the current TU itself.
    external_mfh: [Option<u8>; MAX_MFH_NUM as usize],
    active: Option<Av2LayerSelection>,
}

impl Scope {
    fn sources(&self) -> impl Iterator<Item = &Av2LayerSource> {
        self.msdo.iter().chain(self.atlases.iter().flatten()).chain(
            self.records
                .iter()
                .chain(&self.sequences)
                .flatten()
                .chain(self.active.iter())
                .flat_map(Av2LayerSelection::sources),
        )
    }
}

#[derive(Debug, Default, Clone)]
struct Namespace {
    live: Option<Arc<Scope>>,
    // First leading TU saves the non-leading view. Further leading TUs
    // can see each other's declarations but never overwrite that view.
    regular: Option<Arc<Scope>>,
    access: u64,
}

impl Namespace {
    fn enter(&mut self, is_leading: bool) {
        if is_leading {
            self.regular
                .get_or_insert_with(|| self.live.clone().unwrap_or_default());
        } else if let Some(regular) = self.regular.take() {
            self.live = Some(regular);
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Bank {
    layers: [Namespace; NAMESPACES],
}

impl Bank {
    fn scope(&self, x: u8) -> Option<&Scope> {
        self.layers[usize::from(x)].live.as_deref()
    }

    fn scope_mut(&mut self, x: u8) -> &mut Scope {
        Arc::make_mut(
            self.layers[usize::from(x)]
                .live
                .get_or_insert_with(Arc::default),
        )
    }

    fn scopes(&self) -> impl Iterator<Item = &Scope> {
        self.layers
            .iter()
            .flat_map(|s| s.live.iter().chain(&s.regular))
            .map(Arc::as_ref)
    }

    fn sources(&self) -> impl Iterator<Item = &Av2LayerSource> {
        self.scopes().flat_map(Scope::sources)
    }

    fn msdo(&self) -> Option<&Av2LayerSource> {
        self.scope(GLOBAL)?.msdo.as_ref()
    }

    fn atlas(&self, x: u8, id: u8) -> Option<&Av2LayerSource> {
        self.scope(x)?.atlases.get(usize::from(id))?.as_ref()
    }

    fn record(&self, x: u8, id: u8) -> Option<&Av2LayerSelection> {
        self.scope(x)?.records.get(usize::from(id))?.as_ref()
    }

    fn global(&self, external: &Self, access: u64, id: u8) -> Option<Av2LayerSource> {
        self.record(GLOBAL, id)
            .and_then(Av2LayerSelection::global)
            .filter(|s| s.available(access))
            .or_else(|| external.record(GLOBAL, id)?.global())
            .cloned()
    }

    fn binding(
        &self,
        external: &Self,
        x: u8,
        id: u8,
        offset: usize,
    ) -> Av2CodecResult<Av2LayerSelection> {
        let access = self.layers[usize::from(x)].access;
        if let Some(local) = self.record(x, id) {
            return Ok(local.clone());
        }
        let global = self
            .global(external, access, id)
            .ok_or_else(|| Problem::UnresolvedLayerConfig(id).at(offset))?;
        Ok(Av2LayerSelection {
            global: Some(global),
            ..Default::default()
        })
    }

    fn new_record(
        &self,
        external: &Self,
        source: Av2LayerSource,
    ) -> Av2CodecResult<Av2LayerSelection> {
        let mut selected = Av2LayerSelection::default();
        let offset = source.offset();
        match source.record() {
            Record::Global(_) => selected.global = Some(source),
            Record::Local(local) => {
                let x = local.xlayer_id;
                let access = self.layers[usize::from(x)].access;
                if let Some(id) = source.record().global_id() {
                    selected.global = Some(
                        self.global(external, access, id)
                            .ok_or_else(|| Problem::UnresolvedLayerConfig(id).at(offset))?,
                    );
                }
                if let Some(id) = local.lcr_local_atlas_id {
                    selected.local_atlas = Some(
                        self.atlas(x, id)
                            .ok_or_else(|| Problem::UnresolvedAtlas(id).at(offset))?
                            .clone(),
                    );
                }
                selected.local = Some(source);
            }
        }
        Ok(selected)
    }

    // §7.6 moves the namespace while stored OBUs keep their original X.
    // Global declarations can be referenced from any namespace.
    fn affected(x: u8) -> std::ops::Range<usize> {
        if x == GLOBAL {
            0..NAMESPACES
        } else {
            let i = usize::from(x);
            i..i + 1
        }
    }

    fn replaced_by(&self, source: &Av2LayerSource) -> Option<(u8, Av2LayerSource)> {
        let obu = source.obu();
        let x = obu.header().xlayer_id();
        let slot = match obu.header().obu_type {
            Kind::Msdo => self.msdo(),
            Kind::AtlasSegment => self.atlas(x, source.atlas().atlas_segment_id),
            Kind::LayerConfigurationRecord => self
                .record(x, source.record().id())
                .and_then(Av2LayerSelection::primary),
            _ => unreachable!("layer parameter type"),
        };
        slot.filter(|old| !source.same_in_namespace(old))
            .map(|old| (x, old.clone()))
    }

    // A replacement must not leave indirect references to a superseded
    // declaration in other slots. Frames already handed out own their copies.
    fn forget(&mut self, x: u8, old: &Av2LayerSource) {
        let replaced = |s: &Av2LayerSource| old.same_in_namespace(s);
        for namespace in &mut self.layers[Self::affected(x)] {
            let Some(scope) = &mut namespace.live else {
                continue;
            };
            if !scope.sources().any(replaced) {
                continue;
            }
            let scope = Arc::make_mut(scope);
            for slot in scope
                .atlases
                .iter_mut()
                .chain(std::iter::once(&mut scope.msdo))
            {
                if slot.as_ref().is_some_and(replaced) {
                    *slot = None;
                }
            }
            for slot in scope.records.iter_mut().chain(&mut scope.sequences) {
                if slot.as_ref().is_some_and(|s| s.sources().any(replaced)) {
                    *slot = None;
                }
            }
        }
    }

    fn retained_heap_bytes(&self) -> usize {
        let arc = 2 * size_of::<usize>();
        arc + size_of::<Self>()
            + self.scopes().count() * (arc + size_of::<Scope>())
            + self
                .sources()
                .map(Av2LayerSource::retained_heap_bytes)
                .sum::<usize>()
    }
}

#[derive(Debug, Default, Clone)]
struct Unit {
    present: u32,
    leading: u32,
    access: u32,
    closed: u32,
    msdo_seen: bool,
    before_access: bool,
    // Copy only when a definition first supersedes an external declaration.
    // A failed TU cannot retire anything, even if an earlier OBU was valid.
    pending_external: Option<Arc<Bank>>,
    ends_multistream: bool,
    embedded: [u8; NAMESPACES],
    first: Option<Common>,
    order_hint: Option<i32>,
    tiles: Option<(Vec<u32>, Vec<u32>)>,
}

#[derive(Debug, Clone)]
struct Common {
    global: Option<Av2LayerSource>,
    offset: usize,
    monotonic: bool,
    hint_bits: Option<u8>,
    ip2_layers: Option<u32>,
}

// §7.3.2. Option<large_picture> encodes both the even-allocation flag and
// its conditional index. Changing a sub-stream's xlayer ID is not a boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Allocation {
    profile: Av2Profile,
    level: Av2Level,
    tier: bool,
    streams: usize,
    large_picture: Option<u8>,
}

impl From<&Av2Msdo> for Allocation {
    fn from(value: &Av2Msdo) -> Self {
        Self {
            profile: value.multistream_profile_idc,
            level: value.multistream_level_idx,
            tier: value.multistream_tier,
            streams: value.sub_streams.len(),
            large_picture: value.multistream_large_picture_idc,
        }
    }
}

/// Only the CMVS boundary facts survive an out-of-band parameter change.
/// An X-layer renumbering preserves these values and the logical stream IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MultistreamConfig {
    allocation: Option<Allocation>,
    global_id: Option<u8>,
    monotonic: bool,
}

impl MultistreamConfig {
    fn ends(self, allocation: Option<Allocation>, global: impl FnOnce() -> bool) -> bool {
        match allocation {
            Some(value) => self.allocation.is_some_and(|a| a != value),
            None => !global(),
        }
    }

    pub(crate) fn ends_before(self, next: Option<Self>) -> bool {
        self.ends(next.and_then(|n| n.allocation), || {
            next.is_some_and(|n| n.global_id.is_some())
        })
    }
}

impl Unit {
    fn supersede(&mut self, external: &Arc<Bank>, source: &Av2LayerSource) {
        if source.is_external() || self.leading != 0 {
            return;
        }
        let initial = self.pending_external.as_ref().unwrap_or(external);
        if let Some((x, old)) = initial.replaced_by(source) {
            let pending = self
                .pending_external
                .get_or_insert_with(|| external.clone());
            Arc::make_mut(pending).forget(x, &old);
        }
    }

    fn boundaries(records: &[Av2LocatedObu]) -> Self {
        let mut unit = Self::default();
        for rec in records.iter().filter(|r| r.obu.starts_frame()) {
            let h = rec.obu.header();
            let bit = 1 << h.xlayer_id();
            unit.present |= bit;
            if leading(h.obu_type) {
                unit.leading |= bit;
            }
            if h.obu_type == Kind::ClosedLoopKey {
                unit.closed |= bit;
            }
            if matches!(
                h.obu_type,
                Kind::ClosedLoopKey | Kind::OpenLoopKey | Kind::RasFrame
            ) {
                unit.access |= bit;
            }
        }
        unit
    }

    fn check_common(
        &mut self,
        seq: &Av2SequenceHeader,
        selected: &Av2LayerSelection,
        offset: usize,
    ) -> Av2CodecResult<()> {
        let global = selected.global();
        let monotonic = seq.prefix.monotonic_output_order_flag;
        let hint_bits = seq.sequence_inter_config.order_hint_bits_minus_1;
        let Some(first) = &self.first else {
            self.first = Some(Common {
                global: global.cloned(),
                offset,
                monotonic,
                hint_bits,
                ip2_layers: selected.ip2_layers(),
            });
            return Ok(());
        };
        if !same_optional(first.global.as_ref(), global) {
            return Err(Problem::LayerConfigChange.at(offset));
        }
        if (global.is_some() || selected.msdo().is_some())
            && (first.monotonic != monotonic
                || (selected.constrain_hints() && first.hint_bits != hint_bits))
        {
            return Err(Problem::MultistreamChange.at(offset));
        }
        Ok(())
    }
}

/// Bounded declaration history and per-TU cross-layer checks. The caller
/// commits a successful unit with `finish_temporal_unit` or invalidates
/// in-band history with `discard_in_band` after a failed unit.
#[derive(Debug, Default, Clone)]
pub struct Av2LayerContext {
    external: Arc<Bank>,
    live: Arc<Bank>,
    unit: Unit,
    serial: u64,
    multistream: Option<MultistreamConfig>,
    // Counts are physical before the first MSDO, including standalone X.
    embedded: [u8; NAMESPACES],
}

impl Av2LayerContext {
    pub(crate) fn multistream_config(&self) -> Option<MultistreamConfig> {
        self.multistream
    }

    /// Restore surviving external declarations after a discontinuity.
    pub fn discard_in_band(&mut self) {
        self.live = self.external.clone();
        self.unit = Unit::default();
        self.serial = 0;
        self.multistream = None;
        self.embedded.fill(0);
    }

    /// Original offsets of definitions still reachable through any binding.
    pub fn offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.live
            .sources()
            .chain(self.external.sources())
            .map(Av2LayerSource::offset)
    }

    // The external bank can only lose slots after installation. Check its
    // namespace rather than offsets, which may coincide with in-band ones.
    pub(crate) fn retains_external(&self, obu: &Av2Obu) -> bool {
        let x = obu.header().xlayer_id();
        if let Some(lcr) = obu.layer_configuration_record() {
            self.external.record(x, lcr.id()).is_some()
        } else if let Some(atlas) = obu.atlas_segment() {
            self.external.atlas(x, atlas.atlas_segment_id).is_some()
        } else if let Some(seq) = obu.sequence_header() {
            seq.seq_lcr_id == 0
                || self
                    .external
                    .scope(x)
                    .is_some_and(|scope| scope.sequences[usize::from(seq.seq_header_id)].is_some())
        } else {
            obu.msdo().is_none() || self.external.msdo().is_some()
        }
    }

    /// Conservative storage charge including retained snapshots and tile boundaries.
    pub fn retained_heap_bytes(&self) -> usize {
        self.live.retained_heap_bytes()
            + self
                .unit
                .pending_external
                .as_ref()
                .map_or(0, |bank| bank.retained_heap_bytes())
            + if Arc::ptr_eq(&self.live, &self.external) {
                0
            } else {
                self.external.retained_heap_bytes()
            }
            + self
                .unit
                .tiles
                .as_ref()
                .map_or(0, |(c, r)| (c.capacity() + r.capacity()) * size_of::<u32>())
    }

    // The first CLK is sufficient because all selections must use the same
    // global record. Inspect only the parsed IDs preceding that CLK, without
    // touching the live tables. The full pass validates each reference and
    // checks the prediction before committing the unit.
    fn closed_uses_global(&self, records: &[Av2LocatedObu]) -> bool {
        let Some((index, record)) = records.iter().enumerate().find(|(_, rec)| {
            rec.obu.header().obu_type == Kind::ClosedLoopKey && rec.obu.starts_frame()
        }) else {
            return false;
        };
        let x = record.obu.header().xlayer_id();
        let prefix = record.obu.frame_header().expect("first tile group");
        let previous = |end| {
            records[..end]
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, r)| r.obu.header().xlayer_id() == x)
        };
        let id = prefix.seq_header_id_in_frame_header.or_else(|| {
            let m = prefix.cur_mfh_id?;
            previous(index)
                .find_map(|(_, r)| {
                    let h = r.obu.multi_frame_header()?;
                    (h.mfh_id_minus_1 + 1 == m).then_some(h.mfh_seq_header_id)
                })
                .or_else(|| self.external.scope(x)?.external_mfh[usize::from(m)])
        });
        let Some(id) = id else { return false };
        let sequence = previous(index).find_map(|(i, r)| {
            let p = r.obu.sequence_header()?;
            (p.seq_header_id == id).then_some((i, p.seq_lcr_id))
        });
        let Some((pos, lcr)) = sequence else {
            return self
                .external
                .scope(x)
                .and_then(|s| s.sequences[usize::from(id)].as_ref())
                .is_some_and(|s| s.global().is_some());
        };
        if lcr == 0 {
            return false;
        }
        previous(pos)
            .find_map(|(_, r)| {
                let local = r.obu.layer_configuration_record()?;
                (local.id() == lcr).then_some(local.global_id().is_some())
            })
            .unwrap_or_else(|| {
                self.external
                    .record(x, lcr)
                    .is_none_or(|s| s.global().is_some())
            })
    }

    /// Whether the preceding coded multistream video sequence ends here.
    /// Available after `begin_temporal_unit`, before any picture is parsed.
    pub fn ends_multistream(&self) -> bool {
        self.unit.ends_multistream
    }

    /// §7.4.6. A stream absent from this TU keeps its references. A
    /// declared stream which has not started yet has no history to lose.
    pub(crate) fn all_active_streams_restart(&self, non_closed: u32, present: u32) -> bool {
        let restart = (self.unit.closed & present) | non_closed;
        present == restart
            && self
                .unit
                .embedded
                .iter()
                .enumerate()
                .all(|(x, &count)| count == 0 || restart & (1 << x) != 0)
            && (present.count_ones() == 1
                || self.live.msdo().is_some()
                || self.unit.first.as_ref().is_some_and(|f| f.global.is_some()))
    }

    /// Identify independently accessible layers and sequence boundaries
    /// before processing this TU's first declaration. Returned pairs are
    /// simultaneous old and new X identifiers for continuing §7.6 streams.
    pub fn begin_temporal_unit(
        &mut self,
        records: &[Av2LocatedObu],
    ) -> Av2CodecResult<Vec<(u8, u8)>> {
        let renamed = self.prepare_temporal_unit(records)?;
        self.enter_temporal_unit(None);
        Ok(renamed)
    }

    // The assembler must move per-stream state before deciding which
    // physical layers still await their own random access point.
    pub(crate) fn prepare_temporal_unit(
        &mut self,
        records: &[Av2LocatedObu],
    ) -> Av2CodecResult<Vec<(u8, u8)>> {
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or_else(|| Problem::UnitLimit.at(records.first().map_or(0, |r| r.offset)))?;
        self.unit = Unit::boundaries(records);
        let mut renamed = Vec::new();
        let msdo = if self.unit.access != 0 {
            records
                .iter()
                .find_map(|r| r.obu.msdo())
                .or_else(|| self.external.msdo().map(Av2LayerSource::operation))
        } else {
            None
        };
        if self.unit.access != 0
            && let Some(previous) = self.multistream
        {
            self.unit.ends_multistream = self.unit.closed != 0
                && previous.ends(msdo.map(Allocation::from), || {
                    self.closed_uses_global(records)
                });
            // §7.3.2 permits reassignment without ending the CMVS. The
            // logical decoder is the array index, including when absent
            // from this TU. The original parameter OBUs keep their X IDs.
            if !self.unit.ends_multistream
                && let (Some(old), Some(new)) = (self.live.msdo(), msdo)
            {
                for (a, b) in old.operation().sub_streams.iter().zip(&new.sub_streams) {
                    if a.sub_xlayer_id != b.sub_xlayer_id {
                        renamed.push((a.sub_xlayer_id, b.sub_xlayer_id));
                    }
                }
            }
        }
        if !self.unit.ends_multistream && self.multistream.is_some() {
            self.unit.embedded = self.embedded;
        } else if self.multistream.is_none()
            && let Some(first) = msdo
        {
            // A peer's first CLK does not restart an absent X (§7.4.6).
            // The parameter bank already addresses the old physical X.
            for sub in &first.sub_streams {
                let x = usize::from(sub.sub_xlayer_id);
                self.unit.embedded[x] = self.embedded[x];
            }
        }
        if renamed.is_empty() && !self.unit.ends_multistream {
            return Ok(renamed);
        }
        let bank = Arc::make_mut(&mut self.live);
        if !renamed.is_empty() {
            // Read from one pre-update image so swaps never alias a slot.
            let saved = bank.layers.clone();
            let counts = self.unit.embedded;
            for &(old, _) in &renamed {
                let i = usize::from(old);
                bank.layers[i] = self.external.layers[i].clone();
                self.unit.embedded[i] = 0;
            }
            for &(old, new) in &renamed {
                let (i, j) = (usize::from(old), usize::from(new));
                bank.layers[j] = saved[i].clone();
                self.unit.embedded[j] = counts[i];
            }
        }
        if self.unit.ends_multistream {
            for ns in &mut bank.layers {
                ns.enter(false);
                if let Some(scope) = &mut ns.live
                    && scope.active.is_some()
                {
                    Arc::make_mut(scope).active = None;
                }
            }
        }
        Ok(renamed)
    }

    // A leading picture on a waiting stream must not put a running
    // stream's global declarations in the temporary leading namespace.
    pub(crate) fn enter_temporal_unit(&mut self, started: Option<u32>) -> u32 {
        let waiting = started.map_or(0, |active| self.unit.present & !self.unit.access & !active);
        self.unit.before_access = started == Some(0) && self.unit.access == 0 && waiting != 0;
        self.unit.present &= !waiting;
        self.unit.leading &= !waiting;
        if self.unit.access == 0
            && self.unit.leading == 0
            && !self.live.layers.iter().any(|ns| ns.regular.is_some())
        {
            return waiting;
        }
        let bank = Arc::make_mut(&mut self.live);
        for x in 0..GLOBAL {
            let bit = 1 << x;
            if self.unit.present & bit == 0 {
                continue;
            }
            let ns = &mut bank.layers[usize::from(x)];
            ns.enter(self.unit.leading & bit != 0);
            if self.unit.access & bit != 0 {
                let previous = ns.live.as_deref().and_then(|s| s.active.clone());
                ns.live = self.external.layers[usize::from(x)].live.clone();
                ns.access = self.serial;
                if self.unit.closed & bit == 0 && previous.is_some() {
                    bank.scope_mut(x).active = previous;
                }
            }
        }
        bank.layers[usize::from(GLOBAL)].enter(self.unit.leading != 0);
        if self.unit.access != 0 && (bank.msdo().is_some() || self.external.msdo().is_some()) {
            bank.scope_mut(GLOBAL).msdo = self.external.msdo().cloned();
        }
        waiting
    }

    /// §7.3.1. A global LCR must have been activated, not merely sent.
    /// A waiting-only unit can still use the last active declaration.
    pub(crate) fn declared_layers(&self) -> Option<u32> {
        if let Some(msdo) = self.live.msdo() {
            return Some(
                msdo.operation()
                    .sub_streams
                    .iter()
                    .fold(0, |mask, sub| mask | (1 << sub.sub_xlayer_id)),
            );
        }
        let global = match &self.unit.first {
            Some(first) => first.global.as_ref()?,
            None => self
                .live
                .record(GLOBAL, self.multistream?.global_id?)?
                .global()?,
        };
        let Record::Global(record) = global.record() else {
            unreachable!()
        };
        Some(record.lcr_xlayer_map)
    }

    /// Apply a declaration at its actual input position. A sequence header
    /// freezes the local-first choice before any later declarations arrive.
    pub fn define(&mut self, record: &Av2LocatedObu, external: bool) -> Av2CodecResult<()> {
        let h = record.obu.header();
        let x = h.xlayer_id();
        if external && let Some(mfh) = record.obu.multi_frame_header() {
            let scope = Arc::make_mut(&mut self.live).scope_mut(x);
            scope.external_mfh[usize::from(mfh.mfh_id_minus_1 + 1)] = Some(mfh.mfh_seq_header_id);
            self.external = self.live.clone();
            return Ok(());
        }
        if !matches!(
            h.obu_type,
            Kind::SequenceHeader | Kind::Msdo | Kind::LayerConfigurationRecord | Kind::AtlasSegment
        ) {
            return Ok(());
        }
        if record.obu.encoded_len() > Av2TemporalAssembler::MAX_PARAMETER_BYTES {
            return Err(Problem::ParameterLimit.at(record.offset));
        }
        let unit = (!external).then_some(self.serial);
        let bank = Arc::make_mut(&mut self.live);
        match h.obu_type {
            Kind::SequenceHeader => {
                let p = record.obu.sequence_header().expect("sequence OBU");
                let id = usize::from(p.seq_header_id);
                if p.seq_lcr_id == 0 {
                    if bank.scope(x).is_some_and(|s| s.sequences[id].is_some()) {
                        bank.scope_mut(x).sequences[id] = None;
                    }
                } else {
                    let binding = bank.binding(&self.external, x, p.seq_lcr_id, record.offset)?;
                    bank.scope_mut(x).sequences[id] = Some(binding);
                }
            }
            Kind::LayerConfigurationRecord => {
                let source = Av2LayerSource::new(record, unit);
                let id = source.record().id();
                for ns in &bank.layers[Bank::affected(x)] {
                    let Some(active) = ns.live.as_deref().and_then(|s| s.active.as_ref()) else {
                        continue;
                    };
                    let old = if x == GLOBAL {
                        active.global()
                    } else {
                        active.local()
                    };
                    if old.is_some_and(|s| s.record().id() == id && !s.same_in_namespace(&source)) {
                        return Err(Problem::LayerConfigChange.at(record.offset));
                    }
                }
                let binding = bank.new_record(&self.external, source)?;
                let source = binding.primary().expect("LCR definition");
                self.unit.supersede(&self.external, source);
                if let Some((x, old)) = bank.replaced_by(source) {
                    bank.forget(x, &old);
                }
                bank.scope_mut(x).records[usize::from(id)] = Some(binding);
            }
            Kind::AtlasSegment => {
                let source = Av2LayerSource::new(record, unit);
                let id = usize::from(source.atlas().atlas_segment_id);
                self.unit.supersede(&self.external, &source);
                bank.scope_mut(x).atlases[id] = Some(source);
            }
            Kind::Msdo => {
                let source = Av2LayerSource::new(record, unit);
                if !external
                    && (self.unit.msdo_seen
                        || (self.unit.access == 0
                            && bank
                                .msdo()
                                .map_or(!self.unit.before_access, |old| !old.same(&source))))
                {
                    return Err(Problem::MultistreamChange.at(record.offset));
                }
                let mut used = 0u32;
                for sub in &source.operation().sub_streams {
                    let bit = 1 << sub.sub_xlayer_id;
                    if used & bit != 0 {
                        return Err(Problem::MultistreamChange.at(record.offset));
                    }
                    used |= bit;
                }
                self.unit.supersede(&self.external, &source);
                bank.scope_mut(GLOBAL).msdo = Some(source);
                self.unit.msdo_seen = true;
            }
            _ => unreachable!("parameter kind checked above"),
        }
        if external {
            self.external = self.live.clone();
        }
        Ok(())
    }

    /// Select the declaration captured at the actual sequence header.
    pub fn activate(
        &mut self,
        header: Av2ObuHeader,
        seq: &Av2SequenceHeader,
        offset: usize,
    ) -> Av2CodecResult<Option<Av2LayerSelection>> {
        let x = header.xlayer_id();
        let id = seq.prefix.seq_lcr_id;
        let scope = self.live.scope(x);
        let mut selected = if id == 0 {
            Av2LayerSelection::default()
        } else {
            scope
                .and_then(|s| s.sequences.get(usize::from(seq.prefix.seq_header_id)))
                .and_then(Option::as_ref)
                .filter(|s| s.primary().is_some_and(|p| p.record().id() == id))
                .cloned()
                .ok_or_else(|| Problem::UnresolvedLayerConfig(id).at(offset))?
        };
        selected.msdo = self.live.msdo().cloned();
        // §7.3.8.4 permits a global atlas after its LCR. The local atlas
        // had to be available at the LCR reference itself: keep that source
        // even if a new declaration has since reused its atlas ID.
        if let Some(atlas) = selected.global().and_then(|s| s.record().atlas_id()) {
            let access = self.live.layers[usize::from(x)].access;
            selected.global_atlas = self
                .live
                .atlas(GLOBAL, atlas)
                .filter(|s| s.available(access))
                .or_else(|| self.external.atlas(GLOBAL, atlas))
                .cloned();
            if header.obu_type == Kind::OpenLoopKey && selected.global_atlas.is_none() {
                return Err(Problem::UnresolvedAtlas(atlas).at(offset));
            }
        }
        if let Some(previous) = scope.and_then(|s| s.active.as_ref())
            && !previous.same_active_records(&selected)
        {
            return Err(Problem::LayerConfigChange.at(offset));
        }
        selected.validate(x, seq).map_err(|e| e.at_frame(offset))?;
        self.unit.check_common(seq, &selected, offset)?;
        self.unit.embedded[usize::from(x)] = seq.prefix.seq_max_mlayer_cnt_minus_1 + 1;
        if selected.primary().is_none() && selected.msdo().is_none() {
            return Ok(None);
        }
        if selected.primary().is_some() && scope.is_none_or(|s| s.active.is_none()) {
            Arc::make_mut(&mut self.live).scope_mut(x).active = Some(Av2LayerSelection {
                local: selected.local.clone(),
                global: selected.global.clone(),
                ..Default::default()
            });
        }
        Ok(Some(selected))
    }

    /// Check the actual coded dimensions, output order and physical tile starts.
    pub fn observe_frame(&mut self, frame: &Av2CodedFrame, offset: usize) -> Av2CodecResult<()> {
        let Some(selected) = frame.layer_selection() else {
            return Ok(());
        };
        let h = frame.header();
        let seq = frame.config().syntax();
        let info = frame.info();
        let size = info.coded_size(
            seq,
            frame
                .config()
                .multi_frame()
                .and_then(Av2Obu::multi_frame_header),
        );
        for src in selected.local().into_iter().chain(selected.global()) {
            if let Some(layer) = src.xlayer_info(h.xlayer_id()) {
                layer
                    .validate_frame_context(h, size)
                    .map_err(|e| e.at_frame(offset))?;
            }
        }
        if selected.constrain_hints()
            && frame.output() != Av2Output::NotOutput
            && let Some(hint) = info.display_order_hint()
            && self
                .unit
                .order_hint
                .replace(hint)
                .is_some_and(|old| old != hint)
        {
            return Err(Problem::FrameOrder.at(offset));
        }
        if selected
            .global_record()
            .is_some_and(|g| g.lcr_enforce_tile_alignment_flag)
            && let (Some(tiles), Some(size)) = (&info.tile_info, size)
        {
            let intra = matches!(h.obu_type, Kind::ClosedLoopKey | Kind::OpenLoopKey)
                || info.frame_is_inter == Some(false);
            let (columns, rows) = tiles.tile_starts(seq, size, h.obu_type, intra);
            if let Some((c, r)) = &self.unit.tiles {
                if columns.ne(c.iter().copied()) || rows.ne(r.iter().copied()) {
                    return Err(Problem::TileRange.at(offset));
                }
            } else {
                self.unit.tiles = Some((columns.collect(), rows.collect()));
            }
        }
        Ok(())
    }

    /// Commit external supersession after every layer of the TU succeeded.
    pub fn finish_temporal_unit(&mut self) -> Av2CodecResult<()> {
        if let Some(first) = &self.unit.first {
            // Table A.3 counts all signalled streams, including the ones
            // absent from this TU. A stream not yet seen has at least one
            // embedded layer. Count after all simultaneous sequence changes.
            if let Some(map) = first.ip2_layers {
                let layers: u32 = (0..GLOBAL)
                    .filter(|x| map & (1 << x) != 0)
                    .map(|x| u32::from(self.unit.embedded[usize::from(x)].max(1)))
                    .sum();
                if layers > Av2LcrInterop::IP2_MAX_LAYERS {
                    return Err(
                        Av2CodecError::invalid("number_of_layers", layers).at_frame(first.offset)
                    );
                }
            }
            let msdo = self.live.msdo().map(Av2LayerSource::operation);
            let global_id = first.global.as_ref().map(|s| s.record().id());
            let config = (global_id.is_some() || msdo.is_some()).then(|| MultistreamConfig {
                allocation: msdo.map(Allocation::from),
                global_id,
                monotonic: first.monotonic,
            });
            if let Some(previous) = self.multistream_config() {
                let ends = self.unit.closed != 0 && previous.ends_before(config);
                if ends != self.unit.ends_multistream {
                    return Err(Problem::MultistreamChange.at(first.offset));
                }
                if !ends {
                    if previous.global_id != global_id {
                        return Err(Problem::LayerConfigChange.at(first.offset));
                    }
                    if previous.monotonic != first.monotonic
                        || previous.allocation.is_some() != msdo.is_some()
                    {
                        return Err(Problem::MultistreamChange.at(first.offset));
                    }
                }
            }
            self.multistream = config;
        }
        // The MSDO may have remapped an absent stream even when no
        // selected frame was reconstructed in this TU.
        if self.unit.first.is_some() || self.multistream.is_some() {
            self.embedded = self.unit.embedded;
        }
        if let Some(pending) = self.unit.pending_external.take() {
            self.external = pending;
        }
        self.unit = Unit::default();
        Ok(())
    }
}
