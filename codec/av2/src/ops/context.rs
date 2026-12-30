//! Decoder-order bindings for AV2 §§6.10, 6.11 and 7.3.8.5.
//! In-band updates retain resolved maps, colours, limits and their sources. External
//! definitions also retain the original syntax to recognize identical repetitions.
//! Inheriting a map copies its resolved value, never a mutable slot or an
//! unbounded chain of references to superseded sets.

use std::sync::Arc;

use super::{
    Av2BufferRemovalTiming, Av2OperatingPointLayers, Av2OperatingPointSet, Av2OpsColorInfo,
    Av2OpsLayerReference, Av2OpsLayerSource, Av2OpsMlayerInfo, Av2OpsProfileTierLevel, MAX_POINTS,
    OPS_ID_BITS,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    lcr::Av2LcrConfiguration,
    obu::{Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2LayerMapError, Av2SequenceHeader, Av2TileGeometry, MAX_NUM_MLAYERS, MAX_NUM_TLAYERS},
};

type Key = (u8, u8);

/// The declaration selected in the caller's input domain. Offsets alone
/// need not be unique across in-band and external inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2OperatingPointSetSource {
    pub xlayer_id: u8,
    pub ops_id: u8,
    pub offset: usize,
    pub external: bool,
}

impl Av2OperatingPointSetSource {
    fn key(self) -> Key {
        (self.xlayer_id, self.ops_id)
    }
}

/// One point of a specific declaration, even after the slot is reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2OperatingPointSource {
    pub set: Av2OperatingPointSetSource,
    pub op_index: u8,
}

/// Colour declaration of one active point (§§6.10.1, 6.10.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2OperatingPointColor {
    /// The declaring set and point, independently of any inherited layer map.
    pub source: Av2OperatingPointSource,
    /// Selected extended layers. A local set selects only its own layer.
    pub xlayer_map: u32,
    /// Original selector, explicit values when present and range flag.
    pub info: Av2OpsColorInfo,
    layers: ColorLayers,
}

// §6.10.2. Global points signal either no embedded maps, or one
// explicit/inherited map per selected X in ascending order. Keep the
// common single-map case inline and share distinct maps across TUs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ColorLayers {
    All,
    Uniform(Av2OpsMlayerInfo),
    PerLayer(Arc<[Av2OpsMlayerInfo]>),
}

impl Av2OperatingPointColor {
    /// Whether this point selects the picture's extended, embedded and
    /// temporal layer. An absent map and a signalled empty map differ.
    pub fn applies_to(&self, header: Av2ObuHeader) -> bool {
        let bit = 1u32 << header.xlayer_id();
        if self.xlayer_map & bit == 0 {
            return false;
        }
        let map = match &self.layers {
            ColorLayers::All => return true,
            ColorLayers::Uniform(map) => map,
            ColorLayers::PerLayer(maps) => {
                let index = (self.xlayer_map & (bit - 1)).count_ones() as usize;
                let Some(map) = maps.get(index) else {
                    return false;
                };
                map
            }
        };
        map.includes(header.mlayer_id(), header.tlayer_id())
    }

    /// Compare the declaring slot, colour and resolved selection. Moving
    /// the OBU between an external header and a sample changes its origin.
    pub fn same_parameters(&self, other: &Self) -> bool {
        self.source.set.key() == other.source.set.key()
            && self.source.op_index == other.source.op_index
            && self.xlayer_map == other.xlayer_map
            && self.layers == other.layers
            && self.info == other.info
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        match &self.layers {
            ColorLayers::PerLayer(maps) => ARC_HEADER + size_of_val(maps.as_ref()),
            _ => 0,
        }
    }
}

/// The exact layer map used by a point, its original explicit declaration
/// and the immediate reference, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2ResolvedLayerMap {
    pub xlayer_id: u8,
    pub info: Av2OpsMlayerInfo,
    pub origin: Av2OperatingPointSource,
    pub inherited_from: Option<Av2OperatingPointSource>,
}

const ARC_HEADER: usize = 2 * size_of::<usize>();

fn vector_storage<T>(items: &Vec<T>) -> usize {
    ARC_HEADER + size_of::<Vec<T>>() + items.capacity() * size_of::<T>()
}

#[derive(Debug, Clone)]
struct ActiveSet {
    source: Av2OperatingPointSetSource,
    // OPS persists across CVS boundaries (§6.10.1). Availability for a
    // new reference at random access is a separate condition (§7.3.8.1).
    available: bool,
    points: Arc<[ActivePoint]>,
    // Also shared by a semantically identical in-band repetition until
    // the next random access. A different replacement severs this link.
    external_syntax: Option<Arc<Av2OperatingPointSet>>,
}

/// Selection bound at OPS activation (§6.10.2). Physical X identifiers
/// are resolved before using the MSDO to find each logical decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2OperatingPointLayerMap {
    /// Bit X selects physical X. A local point has exactly one bit set.
    pub xlayer_map: u32,
    maps: Arc<[Av2ResolvedLayerMap]>,
}

impl Av2OperatingPointLayerMap {
    /// One explicit or inherited map per selected X, in increasing X
    /// order. No maps means all M/T pairs in each selected X.
    pub fn layers(&self) -> &[Av2ResolvedLayerMap] {
        &self.maps
    }

    /// The signalled map for this X, if present. A present map can
    /// select no M/T pairs, distinct from an absent map.
    pub fn layer(&self, x: u8) -> Option<&Av2ResolvedLayerMap> {
        let index = self.maps.binary_search_by_key(&x, |m| m.xlayer_id).ok()?;
        self.maps.get(index)
    }

    pub(crate) fn includes(&self, h: Av2ObuHeader) -> bool {
        let x = h.xlayer_id();
        self.xlayer_map & (1 << x) != 0
            && self
                .layer(x)
                .is_none_or(|m| m.info.includes(h.mlayer_id(), h.tlayer_id()))
    }

    pub(crate) fn mask(&self, x: u8) -> u32 {
        if self.xlayer_map & (1 << x) == 0 {
            0
        } else {
            self.layer(x).map_or(u32::MAX, |m| m.info.mask())
        }
    }
}

#[derive(Debug)]
struct ActivePoint {
    layers: Av2OperatingPointLayerMap,
    // Only the selection map is inherited. A global point can signal
    // requirements even when ops_mlayer_info_idc is zero.
    profiles: Box<[(u8, Av2OpsProfileTierLevel)]>,
    configuration: Option<Av2LcrConfiguration>,
    color: Option<Av2OperatingPointColor>,
}

/// Active operating points intersected with the frame units of one TU.
/// X values are the signalled identifiers, including after MSDO reassignments.
/// The assembler owns the declarations. No point arrays are copied.
pub struct Av2OperatingPointScope<'a> {
    sets: &'a [ActiveSet],
    // One bit per (M,T) pair in each physical extended layer.
    frames: [u32; GLOBAL_XLAYER_ID as usize],
}

fn layer_bit(h: Av2ObuHeader) -> u32 {
    1 << (u32::from(h.mlayer_id()) * MAX_NUM_TLAYERS + u32::from(h.tlayer_id()))
}

impl<'a> Av2OperatingPointScope<'a> {
    pub(crate) fn new(
        context: &'a Av2OperatingPointContext,
        headers: impl Iterator<Item = Av2ObuHeader>,
    ) -> Self {
        let mut frames = [0; GLOBAL_XLAYER_ID as usize];
        for h in headers {
            frames[usize::from(h.xlayer_id())] |= layer_bit(h);
        }
        Self {
            sets: &context.active,
            frames,
        }
    }

    fn pairs(&self, x: u8) -> impl Iterator<Item = (u8, u8)> {
        let mut mask = self.frames.get(usize::from(x)).copied().unwrap_or(0);
        std::iter::from_fn(move || {
            if mask == 0 {
                return None;
            }
            let p = mask.trailing_zeros();
            mask &= mask - 1;
            Some(((p / MAX_NUM_TLAYERS) as u8, (p % MAX_NUM_TLAYERS) as u8))
        })
    }

    /// Bit M is set if this TU contains a frame in X/M at any temporal layer.
    /// Global declarations do not count as frames.
    pub fn mlayer_mask(&self, xlayer_id: u8) -> u8 {
        self.pairs(xlayer_id).fold(0, |mask, (m, _)| mask | 1 << m)
    }

    /// Number of points in the exact (X, ID) namespace, zero if absent.
    /// A global set and local sets with the same ID are independent (§6.10.1).
    pub fn point_count(&self, set_xlayer_id: u8, ops_id: u8) -> u8 {
        lookup(self.sets, (set_xlayer_id, ops_id)).map_or(0, |set| set.points.len() as u8)
    }

    /// Declared point counts by (X, OPS ID), in namespace order. Unlike the
    /// frame mask, this includes points with no selected frame in this TU.
    pub fn point_counts(&self) -> impl ExactSizeIterator<Item = ((u8, u8), u8)> + '_ {
        self.sets
            .iter()
            .map(|set| (set.source.key(), set.points.len() as u8))
    }

    /// Bit i is set if point i selects an actual frame in this TU (§§6.10.2,
    /// 6.10.7). A declared point need not select any frames. New references
    /// after random access still require an available declaration (§7.3.8.5).
    pub fn point_mask(&self, set_xlayer_id: u8, ops_id: u8) -> u8 {
        let Some(set) = lookup(self.sets, (set_xlayer_id, ops_id)) else {
            return 0;
        };
        let mut mask = 0;
        for (i, point) in set.points.iter().enumerate() {
            let selected = self
                .frames
                .iter()
                .enumerate()
                .any(|(x, &pairs)| pairs != 0 && point.layers.mask(x as u8) & pairs != 0);
            if selected {
                mask |= 1 << i;
            }
        }
        mask
    }
}

fn lookup(sets: &[ActiveSet], key: Key) -> Option<&ActiveSet> {
    let index = sets.binary_search_by_key(&key, |s| s.source.key()).ok()?;
    sets.get(index)
}

fn inherit(
    sets: &[ActiveSet],
    previous: &[ActivePoint],
    current: Av2OperatingPointSetSource,
    reference: Av2OpsLayerReference,
    x: u8,
) -> Av2CodecResult<Av2ResolvedLayerMap> {
    let id = reference.ops_embedded_ops_id;
    let index = reference.ops_embedded_op_index;
    let (source, points) = if id == current.ops_id {
        (current, previous)
    } else {
        let set = lookup(sets, (current.xlayer_id, id))
            .filter(|s| s.available)
            .ok_or_else(|| Av2CodecError::invalid("ops_embedded_ops_id", id))?;
        (set.source, set.points.as_ref())
    };
    let inherited = points
        .get(usize::from(index))
        .and_then(|point| point.layers.layer(x))
        .ok_or_else(|| Av2CodecError::invalid("ops_embedded_op_index", index))?;
    Ok(Av2ResolvedLayerMap {
        inherited_from: Some(Av2OperatingPointSource {
            set: source,
            op_index: index,
        }),
        ..*inherited
    })
}

impl ActiveSet {
    fn bindings(&self) -> impl Iterator<Item = (Av2OperatingPointSource, &ActivePoint)> {
        self.points.iter().enumerate().map(|(index, point)| {
            let source = Av2OperatingPointSource {
                set: self.source,
                op_index: index as u8,
            };
            (source, point)
        })
    }

    fn resolve(
        sets: &[Self],
        source: Av2OperatingPointSetSource,
        update: &Av2OperatingPointSet,
    ) -> Av2CodecResult<Self> {
        let references = if update.ops_reset_flag { &[][..] } else { sets };
        let mut points = Vec::with_capacity(update.operating_points().len());
        for (index, point) in update.operating_points().iter().enumerate() {
            let origin = Av2OperatingPointSource {
                set: source,
                op_index: index as u8,
            };
            let explicit = |xlayer_id, info| Av2ResolvedLayerMap {
                xlayer_id,
                info,
                origin,
                inherited_from: None,
            };
            let mut profiles = Vec::new();
            let mut configuration = None;
            let (xlayer_map, maps) = match &point.layers {
                Av2OperatingPointLayers::Local(layer) => {
                    if let Some(ptl) = layer.ops_seq_profile_tier_level_info {
                        profiles.push((source.xlayer_id, ptl));
                    }
                    (
                        1 << source.xlayer_id,
                        vec![explicit(source.xlayer_id, layer.ops_mlayer_info)],
                    )
                }
                Av2OperatingPointLayers::Global(global) => {
                    configuration = global.ops_aggregate_info.map(|a| a.ops_config_idc);
                    let mut maps = Vec::new();
                    for layer in &global.layers {
                        let x = layer.xlayer_id;
                        if let Some(ptl) = layer.ops_seq_profile_tier_level_info {
                            profiles.push((x, ptl));
                        }
                        maps.push(match layer.ops_mlayer_info {
                            Av2OpsLayerSource::Absent => continue,
                            Av2OpsLayerSource::Explicit(info) => explicit(x, info),
                            Av2OpsLayerSource::Inherited(reference) => {
                                inherit(references, &points, source, reference, x)?
                            }
                        });
                    }
                    (global.ops_xlayer_map, maps)
                }
            };
            let color = point.ops_color_info.map(|info| Av2OperatingPointColor {
                source: origin,
                xlayer_map,
                info,
                layers: match maps.as_slice() {
                    [] => ColorLayers::All,
                    [first, rest @ ..] if rest.iter().all(|m| m.info == first.info) => {
                        ColorLayers::Uniform(first.info)
                    }
                    _ => ColorLayers::PerLayer(maps.iter().map(|m| m.info).collect()),
                },
            });
            points.push(ActivePoint {
                layers: Av2OperatingPointLayerMap {
                    xlayer_map,
                    maps: maps.into(),
                },
                color,
                profiles: profiles.into_boxed_slice(),
                configuration,
            });
        }
        let external_syntax = if source.external {
            Some(Arc::new(update.clone()))
        } else {
            // Even identical reference fields can resolve to new maps when
            // another slot has been replaced. Compare the resolved values too.
            lookup(sets, source.key())
                .filter(|old| old.external_syntax.as_deref() == Some(update))
                .filter(|old| {
                    old.points.iter().zip(&points).all(|(a, b)| {
                        let identity = |m: &Av2ResolvedLayerMap| (m.xlayer_id, m.info);
                        a.layers
                            .maps
                            .iter()
                            .map(identity)
                            .eq(b.layers.maps.iter().map(identity))
                    })
                })
                .and_then(|old| old.external_syntax.clone())
        };
        Ok(Self {
            source,
            available: true,
            external_syntax,
            points: points.into(),
        })
    }

    fn retained_heap_bytes(&self) -> usize {
        let definition = if self.source.external {
            self.external_syntax.as_ref().map_or(0, |d| {
                ARC_HEADER + size_of::<Av2OperatingPointSet>() + d.retained_heap_bytes()
            })
        } else {
            0
        };
        definition
            + ARC_HEADER
            + size_of_val(self.points.as_ref())
            + self
                .points
                .iter()
                .map(|point| {
                    ARC_HEADER
                        + size_of_val(point.layers.maps.as_ref())
                        + size_of_val(point.profiles.as_ref())
                        + point
                            .color
                            .as_ref()
                            .map_or(0, Av2OperatingPointColor::retained_heap_bytes)
                })
                .sum::<usize>()
    }
}

// A reset or a temporarily absent decoder model does not start a new
// coded video sequence. Keep the first known total independently of slots.
#[derive(Debug, Clone)]
struct DelaySums {
    key: Key,
    totals: [Option<u64>; MAX_POINTS as usize],
}

/// Bounded, copy-on-write availability and selection state. There are at most
/// 32 namespaces × 16 IDs and seven points per ID. A local point retains at
/// most one map and a global one at most 31. No OBU bytes are retained.
#[derive(Debug, Default, Clone)]
pub struct Av2OperatingPointContext {
    active: Arc<Vec<ActiveSet>>,
    external: Arc<Vec<ActiveSet>>,
    delays: Arc<Vec<DelaySums>>,
    activated_external_layers: u32,
    before_leading: Option<Arc<Vec<ActiveSet>>>,
}

impl Av2OperatingPointContext {
    /// Install one externally supplied OBU in declaration order. Complete
    /// this phase before applying in-band updates. On success the new
    /// external bank becomes the starting configuration for decoding.
    pub fn apply_external(
        &mut self,
        header: Av2ObuHeader,
        set: &Av2OperatingPointSet,
        offset: usize,
    ) -> Av2CodecResult<()> {
        self.install(header, set, offset, true)
    }

    /// Resolve all references before atomically applying either a complete
    /// update or a reset. A failed update leaves every old binding intact.
    pub fn apply(
        &mut self,
        header: Av2ObuHeader,
        set: &Av2OperatingPointSet,
        offset: usize,
    ) -> Av2CodecResult<()> {
        self.install(header, set, offset, false)
    }

    fn install(
        &mut self,
        header: Av2ObuHeader,
        set: &Av2OperatingPointSet,
        offset: usize,
        external: bool,
    ) -> Av2CodecResult<()> {
        let xlayer_id = header.xlayer_id();
        if header.obu_type != Av2ObuType::OperatingPointSet {
            return Err(Av2CodecError::invalid("obu_type", header.obu_type.as_u8()));
        }
        if xlayer_id != set.xlayer_id {
            return Err(Av2CodecError::invalid("obu_xlayer_id", xlayer_id));
        }
        if set.ops_id >= 1 << OPS_ID_BITS {
            return Err(Av2CodecError::invalid("ops_id", set.ops_id));
        }
        let source = Av2OperatingPointSetSource {
            xlayer_id,
            ops_id: set.ops_id,
            offset,
            external,
        };
        let key = source.key();
        let bank = if external {
            &self.external
        } else {
            &self.active
        };
        let next = (!set.operating_points().is_empty())
            .then(|| ActiveSet::resolve(bank, source, set))
            .transpose()?;
        if external {
            self.discard_in_band();
        } else {
            self.update_delays(key, set, None)?;
        }

        let sets = Arc::make_mut(&mut self.active);
        if set.ops_reset_flag {
            if xlayer_id == GLOBAL_XLAYER_ID {
                sets.clear();
            } else {
                sets.retain(|s| s.source.xlayer_id != xlayer_id);
            }
        }
        // §6.10.1: a zero count cancels only this ID unless a scope-wide
        // reset was requested. A nonempty set replaces its slot as a unit.
        match (sets.binary_search_by_key(&key, |s| s.source.key()), next) {
            (Ok(index), Some(new)) => sets[index] = new,
            (Err(index), Some(new)) => sets.insert(index, new),
            (Ok(index), None) => {
                sets.remove(index);
            }
            (Err(_), None) => {}
        }
        if external {
            self.external = self.active.clone();
        }
        Ok(())
    }

    fn update_delays(
        &mut self,
        key: Key,
        set: &Av2OperatingPointSet,
        activating: Option<u32>,
    ) -> Av2CodecResult<()> {
        let mut totals = self
            .delays
            .iter()
            .find(|d| d.key == key)
            .map_or([None; MAX_POINTS as usize], |d| d.totals);
        let mut updated = false;
        for (i, point) in set.operating_points().iter().enumerate() {
            let Some(model) = point.ops_decoder_model_info else {
                continue;
            };
            if let Some(layers) = activating
                && let Av2OperatingPointLayers::Global(global) = &point.layers
                && global.ops_xlayer_map & layers == 0
            {
                continue;
            }
            let sum = model.total_delay();
            if totals[i].is_some_and(|old| old != sum) {
                return Err(Av2CodecError::invalid(
                    "ops_encoder_buffer_delay",
                    model.ops_encoder_buffer_delay,
                ));
            }
            updated |= totals[i].is_none();
            totals[i] = Some(sum);
        }
        if updated {
            let delays = Arc::make_mut(&mut self.delays);
            if let Some(entry) = delays.iter_mut().find(|d| d.key == key) {
                entry.totals = totals;
            } else {
                delays.push(DelaySums { key, totals });
            }
        }
        Ok(())
    }

    /// Record §6.10.5 totals on the first use of a layer, after its TU
    /// headers have been resolved. External sets overridden before then
    /// are never activated (§7.3.8.1). A global point can select only a
    /// subset of the layers present in the bitstream.
    pub(crate) fn activate_external_models(&mut self, frame_layers: u32) -> Av2CodecResult<()> {
        let layers = frame_layers & !self.activated_external_layers;
        if layers == 0 || self.external.is_empty() {
            return Ok(());
        }
        let active = self.active.clone();
        for set in active.iter().filter(|s| s.source.external) {
            let x = set.source.xlayer_id;
            if x != GLOBAL_XLAYER_ID && layers & (1 << x) == 0 {
                continue;
            }
            let syntax = set.external_syntax.as_deref().expect("external definition");
            self.update_delays(set.source.key(), syntax, Some(layers))
                .map_err(|error| error.at_frame(set.source.offset))?;
        }
        if self.before_leading.is_none() {
            self.activated_external_layers |= layers;
        }
        Ok(())
    }

    /// A CLK starts a new CVS. Unlike an OLK/RAS, it also terminates the
    /// constant-delay-sum interval in §6.10.5.
    pub fn begin_sequence(&mut self, xlayer_id: u8) {
        if xlayer_id == GLOBAL_XLAYER_ID {
            self.activated_external_layers = 0;
        } else if xlayer_id < GLOBAL_XLAYER_ID {
            self.activated_external_layers &= !(1 << xlayer_id);
        }
        if !self.delays.is_empty() {
            Arc::make_mut(&mut self.delays).retain(|d| d.key.0 != xlayer_id);
        }
    }

    /// Mark the start of each TU before applying any of its declarations.
    /// A decoder starting at an open access point can drop entire TUs
    /// containing leading frames (§§7.3.8.1 and 7.4.4).
    pub fn begin_temporal_unit(&mut self, has_leading_frames: bool) {
        if has_leading_frames {
            self.before_leading
                .get_or_insert_with(|| self.active.clone());
        } else if let Some(previous) = self.before_leading.take() {
            self.active = previous;
        }
    }

    /// Called during the TU pre-scan before any declaration in the access
    /// unit. Old in-band sets still describe sequential decoding, but cannot
    /// satisfy a new reference when starting here.
    pub fn random_access(&mut self, xlayer_id: u8) {
        let affected = |s: &ActiveSet| {
            s.available
                && !s.source.external
                && (s.source.xlayer_id == xlayer_id || s.source.xlayer_id == GLOBAL_XLAYER_ID)
        };
        for bank in std::iter::once(&mut self.active).chain(self.before_leading.iter_mut()) {
            if !bank.iter().any(affected) {
                continue;
            }
            for set in Arc::make_mut(bank).iter_mut().filter(|s| affected(s)) {
                if set.external_syntax.is_some() {
                    // A cold start binds to the external source, not to
                    // an unavailable in-band repetition of the same set.
                    *set = lookup(&self.external, set.source.key())
                        .expect("an external copy retains its original binding")
                        .clone();
                } else {
                    set.available = false;
                }
            }
        }
    }

    /// Retire superseded external declarations only after the entire TU
    /// succeeds. A failed or skipped unit cannot supersede external data.
    pub fn commit_temporal_unit(&mut self) {
        if self.before_leading.is_some() || Arc::ptr_eq(&self.active, &self.external) {
            return;
        }
        let current = |old: &ActiveSet| {
            lookup(&self.active, old.source.key()).is_some_and(|s| s.external_syntax.is_some())
        };
        if !self.external.iter().all(current) {
            Arc::make_mut(&mut self.external).retain(current);
        }
    }

    /// Drop a failed in-band history, restoring surviving external data.
    pub fn discard_in_band(&mut self) {
        self.active = self.external.clone();
        self.delays = Arc::default();
        self.activated_external_layers = 0;
        self.before_leading = None;
    }

    /// Resolve BRT in the exact extended layer. Neither a global OPS nor a
    /// different extended layer with the same ID is a timing fallback.
    pub fn validate_timing(
        &self,
        header: Av2ObuHeader,
        timing: &Av2BufferRemovalTiming,
    ) -> Av2CodecResult<Option<Av2OperatingPointSetSource>> {
        if header.obu_type != Av2ObuType::BufferRemovalTiming {
            return Err(Av2CodecError::invalid("obu_type", header.obu_type.as_u8()));
        }
        let Av2BufferRemovalTiming::OperatingPoints(timing) = timing else {
            return Ok(None);
        };
        let set = lookup(&self.active, (header.xlayer_id(), timing.br_ops_id))
            .filter(|s| s.available)
            .ok_or_else(|| Av2CodecError::invalid("br_ops_id", timing.br_ops_id))?;
        if timing.br_time_op.len() != set.points.len() {
            return Err(Av2CodecError::invalid(
                "br_ops_cnt",
                timing.br_time_op.len() as u64,
            ));
        }
        Ok(Some(set.source))
    }

    /// The unfiltered decoder view need not be a declared operating
    /// point (§6.4.1). Recognize a distinct selection of this frame
    /// before allowing unused reference candidates from that view.
    pub(crate) fn has_other_map(
        &self,
        header: Av2ObuHeader,
        selected: &Av2OperatingPointLayerMap,
    ) -> bool {
        let x = header.xlayer_id();
        let mask = selected.mask(x);
        self.points(x).any(|(_, point)| {
            let other = point.layers.mask(x);
            other != mask && other & layer_bit(header) != 0
        })
    }

    /// The declaring point can differ from the source of an inherited
    /// map. A global point can also be active with no signalled M/T maps.
    pub(crate) fn selection(
        &self,
        x: u8,
        ops_id: u8,
        op_index: u8,
    ) -> Option<(Av2OperatingPointSource, &Av2OperatingPointLayerMap)> {
        let set = lookup(&self.active, (x, ops_id))?;
        let point = set.points.get(usize::from(op_index))?;
        Some((
            Av2OperatingPointSource {
                set: set.source,
                op_index,
            },
            &point.layers,
        ))
    }

    /// Resolve the retained map of a specific point, including its original
    /// declaration when a different OPS was subsequently changed or cleared.
    pub fn layer_map(
        &self,
        set_xlayer_id: u8,
        ops_id: u8,
        op_index: u8,
        xlayer_id: u8,
    ) -> Option<&Av2ResolvedLayerMap> {
        self.selection(set_xlayer_id, ops_id, op_index)?
            .1
            .layer(xlayer_id)
    }

    fn points(&self, x: u8) -> impl Iterator<Item = (Av2OperatingPointSource, &ActivePoint)> {
        self.active
            .iter()
            .filter(move |s| s.source.xlayer_id == x || s.source.xlayer_id == GLOBAL_XLAYER_ID)
            .flat_map(ActiveSet::bindings)
    }

    // §6.10.1 persists across CVS boundaries. Availability for a new
    // reference after random access is not a reset of the active colours.
    pub(crate) fn colors(&self, frame_layers: u32) -> impl Iterator<Item = Av2OperatingPointColor> {
        self.active
            .iter()
            .flat_map(|set| set.points.iter())
            .filter_map(|point| point.color.as_ref())
            .filter(move |color| color.xlayer_map & frame_layers != 0)
            .cloned()
    }

    fn maps(&self, x: u8) -> impl Iterator<Item = (Av2OperatingPointSource, &Av2ResolvedLayerMap)> {
        self.points(x)
            .filter_map(move |(source, point)| point.layers.layer(x).map(|map| (source, map)))
    }

    /// Check the selected sub-bitstream against its own declarations
    /// (§6.10.2, Tables A.1, A.8 and A.9). A point may legitimately have
    /// lower limits than the full sequence. Show-existing frames need not
    /// supply new dimensions or a new tile grid. The caller determines the
    /// intermediate buffer requirement from the frame's in-loop filters.
    pub fn frame_conflict(
        &self,
        header: Av2ObuHeader,
        sequence: &Av2SequenceHeader,
        coded: Option<(u32, u32)>,
        tiles: Option<Av2TileGeometry>,
        reserve_intermediate: bool,
    ) -> Option<Av2OperatingPointSource> {
        let x = header.xlayer_id();
        let chroma = sequence.prefix.chroma_format_idc;
        self.points(x).find_map(|(source, point)| {
            let index = point
                .profiles
                .binary_search_by_key(&x, |&(id, _)| id)
                .ok()?;
            if let Some(map) = point.layers.layer(x)
                && !map.info.includes(header.mlayer_id(), header.tlayer_id())
            {
                return None;
            }
            let (_, ptl) = point.profiles[index];
            let conflict = !ptl.ops_seq_profile_idc.allows_chroma(chroma)
                || point.configuration.is_some_and(|config| {
                    !matches!(config, Av2LcrConfiguration::Reserved(_))
                        && !config.allows_chroma(chroma)
                })
                || ptl.ops_level_idx.limits().is_some_and(|l| {
                    !l.allows_frame(
                        ptl.ops_tier_flag,
                        sequence,
                        reserve_intermediate,
                        coded,
                        tiles,
                    )
                });
            conflict.then_some(source)
        })
    }

    /// §6.10.7 is only decidable at activation, not when the OPS precedes
    /// the sequence header. Return the actual conflicting point and row.
    pub fn sequence_conflict(
        &self,
        x: u8,
        sequence: &Av2SequenceHeader,
    ) -> Option<(Av2OperatingPointSource, Av2LayerMapError)> {
        self.maps(x).find_map(|(source, map)| {
            sequence
                .check_layer_dependencies(map.info.ops_mlayer_map, |m| {
                    map.info
                        .tlayer_map(m)
                        .expect("only selected embedded layers are checked")
                })
                .err()
                .map(|error| (source, error))
        })
    }

    /// Check dependency closure for all applicable local and global points.
    pub fn validate_sequence(&self, x: u8, sequence: &Av2SequenceHeader) -> Av2CodecResult<()> {
        if let Some((source, problem)) = self.sequence_conflict(x, sequence) {
            let map = self
                .layer_map(source.set.xlayer_id, source.set.ops_id, source.op_index, x)
                .expect("the conflict identifies a retained map");
            return Err(match problem {
                Av2LayerMapError::Embedded { .. } => {
                    Av2CodecError::invalid("ops_mlayer_map", map.info.ops_mlayer_map)
                }
                Av2LayerMapError::Temporal { mlayer_id, .. } => Av2CodecError::invalid(
                    "ops_tlayer_map",
                    map.info.tlayer_map(mlayer_id).expect("selected row"),
                ),
            });
        }
        Ok(())
    }

    /// §7.3.6: filtering a layer containing CLK/OLK must retain at least
    /// one frame, and the first retained frame must itself be a key frame.
    /// Only the first frame per (embedded, temporal) pair can be decisive.
    pub fn key_frame_conflict(
        &self,
        x: u8,
        frames: impl Iterator<Item = Av2ObuHeader> + Clone,
    ) -> Option<Av2OperatingPointSource> {
        let key = |h: Av2ObuHeader| {
            matches!(
                h.obu_type,
                Av2ObuType::ClosedLoopKey | Av2ObuType::OpenLoopKey
            )
        };
        if self.active.is_empty() || !frames.clone().any(|h| h.xlayer_id() == x && key(h)) {
            return None;
        }
        const PAIRS: usize = MAX_NUM_MLAYERS as usize * MAX_NUM_TLAYERS as usize;
        let mut seen = 0u32;
        let mut first = [(0u8, 0u8, false); PAIRS];
        for h in frames.filter(|h| h.xlayer_id() == x) {
            let m = h.mlayer_id();
            let t = h.tlayer_id();
            let flag = layer_bit(h);
            if seen & flag == 0 {
                first[seen.count_ones() as usize] = (m, t, key(h));
                seen |= flag;
            }
        }
        self.maps(x).find_map(|(source, map)| {
            let selected = first[..seen.count_ones() as usize]
                .iter()
                .find(|&&(m, t, _)| map.info.includes(m, t));
            selected
                .is_none_or(|&(_, _, is_key)| !is_key)
                .then_some(source)
        })
    }

    /// External definitions still available for recovery, in (xlayer_id,
    /// ops_id) order. Call after committing a TU to exclude superseded
    /// declarations. Inherited map origins alone do not keep a slot alive.
    pub(crate) fn external_sources(&self) -> impl Iterator<Item = Av2OperatingPointSetSource> {
        self.external.iter().map(|s| s.source)
    }

    /// All origins still reachable by the current or restored bank. Caller
    /// offsets can repeat, as can the original supplier of an inherited map.
    pub fn offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.active
            .iter()
            .chain(self.external.iter())
            .chain(self.before_leading.iter().flat_map(|sets| sets.iter()))
            .flat_map(|s| {
                std::iter::once(s.source.offset).chain(
                    s.points
                        .iter()
                        .flat_map(|p| p.layers.maps.iter())
                        .filter_map(|m| {
                            m.inherited_from
                                .map(|binding| [binding.set.offset, m.origin.set.offset])
                        })
                        .flatten(),
                )
            })
    }

    /// Include Arc counters, vector capacities, external syntax and point
    /// storage. Shared banks and immutable point arrays are charged once.
    pub fn retained_heap_bytes(&self) -> usize {
        let mut total = vector_storage(&self.delays);
        let banks = [
            Some(&self.active),
            Some(&self.external),
            self.before_leading.as_ref(),
        ];
        for (i, bank) in banks.iter().enumerate() {
            let Some(bank) = *bank else { continue };
            let earlier = banks[..i].iter().flatten();
            if earlier.clone().any(|other| Arc::ptr_eq(bank, other)) {
                continue;
            }
            total += vector_storage(bank);
            for slot in bank.iter() {
                if !earlier.clone().any(|other| {
                    lookup(other, slot.source.key())
                        .is_some_and(|s| Arc::ptr_eq(&s.points, &slot.points))
                }) {
                    total += slot.retained_heap_bytes();
                }
            }
        }
        total
    }
}
