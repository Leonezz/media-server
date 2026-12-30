//! Ordering and resolution of one delimited TU (AV2 §§7.3.3–7.3.8).

use super::{
    Av2AssemblyError as Problem, Av2CodedFrame, Av2DecodeStep, Av2FrameConfig, Av2LocatedObu,
    Av2Output, Av2RandomAccess, Av2TemporalUnit,
    config::{Entry, Parameter, Parameters},
    metadata,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    frame::{
        Av2ContinuationContext, Av2FrameContext, Av2FrameInfo, Av2ReferenceState,
        Av2RestorationType, Av2TileGroup, leading, same_layer,
    },
    obu::{Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
    ops::{Av2OperatingPointContext, Av2OperatingPointSource},
    seq::Av2TileGeometry,
};
use wire_codec::{ByteReader, WireInspectWith};

fn operating_point_error(source: Av2OperatingPointSource) -> Av2CodecError {
    Problem::OperatingPoint {
        id: source.set.ops_id,
        index: source.op_index,
    }
    .at(source.set.offset)
}

// Annex A.4 reserves an extra reconstruction buffer for a qualifying
// DecodeCount == 2 picture. An isolated single-layer CLK is exempt.
fn reserve_intermediate(info: &Av2FrameInfo, kind: Kind, max_mlayer_id: u8) -> bool {
    if (kind == Kind::ClosedLoopKey && max_mlayer_id == 0)
        || !info.intra.as_ref().is_some_and(|i| i.allow_global_intrabc)
    {
        return false;
    }
    info.tools.as_ref().is_some_and(|t| {
        t.deblocking
            .as_ref()
            .is_some_and(|d| d.apply_deblocking_filter[0] || d.apply_deblocking_filter[1])
            || t.gdf.is_some()
            || t.cdef.is_some()
            || t.ccso.is_some()
            || t.restoration.as_ref().is_some_and(|r| {
                r.planes
                    .iter()
                    .any(|p| p.restoration_type != Av2RestorationType::None)
            })
    })
}

fn read_info(
    record: &Av2LocatedObu,
    config: &Av2FrameConfig,
    references: &Av2ReferenceState,
    first_picture_in_tu: bool,
) -> Av2CodecResult<Av2FrameInfo> {
    let offset = record.offset;
    Av2FrameInfo::decode_wire_with(
        &mut ByteReader::new(record.obu.payload().clone()),
        Av2FrameContext {
            header: record.obu.header(),
            references: Some(references),
            first_picture_in_tu,
            sequence: config.sequence(),
            multi_frame: config.multi_frame(),
        },
    )
    .map_err(|error| error.at_frame(offset))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum HeaderOrder {
    #[default]
    Start,
    Msdo,
    Layer,
    OperatingPoint,
    Atlas,
    Metadata,
    Sequence,
    Frames,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum PrefixOrder {
    #[default]
    Start,
    Content,
    MultiFrame,
    Other,
}

#[derive(Default)]
struct Prefix {
    metadata: Vec<Parameter>,
    layer: Option<Av2ObuHeader>,
    content: Option<usize>,
    grain_updates: u8,
    order: PrefixOrder,
    timings: Vec<super::Av2RemovalTimeBinding>,
}

impl Prefix {
    fn add(&mut self, h: Av2ObuHeader, first: bool) -> Result<(), Problem> {
        let order = match h.obu_type {
            Kind::ContentInterpretation => {
                if !first || self.order != PrefixOrder::Start {
                    return Err(Problem::ObuOrder);
                }
                PrefixOrder::Content
            }
            Kind::MultiFrameHeader => PrefixOrder::MultiFrame,
            Kind::BufferRemovalTiming
            | Kind::QuantizationMatrix
            | Kind::FilmGrain
            | Kind::MetadataShort
            | Kind::MetadataGroup => PrefixOrder::Other,
            _ => return Err(Problem::ObuOrder),
        };
        if order < self.order || self.layer.is_some_and(|prev| !same_layer(prev, h)) {
            return Err(Problem::ObuOrder);
        }
        self.layer = Some(h);
        self.order = order;
        Ok(())
    }
}

impl Av2CodedFrame {
    // The actual picture may be smaller than the sequence maximum. Resolve
    // the grid once, then apply all applicable Annex A.4 declarations.
    fn validate_levels(
        &self,
        coded: Option<(u32, u32)>,
        points: &Av2OperatingPointContext,
        offset: usize,
    ) -> Av2CodecResult<()> {
        let seq = self.config.syntax();
        let kind = self.header.obu_type;
        let tiles = match (&self.info.tile_info, coded) {
            (Some(t), Some(size)) => {
                let intra = matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey)
                    || self.info.frame_is_inter == Some(false);
                Some(
                    Av2TileGeometry::from_info(t, seq, size, kind, intra)
                        .ok_or_else(|| Problem::TileRange.at(offset))?,
                )
            }
            _ => None,
        };
        let reserve = reserve_intermediate(&self.info, kind, seq.prefix.max_mlayer_id);
        let level = seq.prefix.seq_level_idx;
        if let Some(limits) = level.limits() {
            if !limits.allows_frame(seq.prefix.seq_tier, seq, reserve, coded, tiles) {
                return Err(Av2CodecError::invalid("seq_level_idx", level.as_u8()).at_frame(offset));
            }
            if let Some(msdo) = self
                .layer_selection()
                .and_then(|selection| selection.msdo())
                .and_then(|source| source.obu().msdo())
                && let Some(allocation) = msdo.substream_limits(self.header.xlayer_id())
                && !allocation.allows_frame(seq, reserve, coded, self.tile_grid)
            {
                return Err(Av2CodecError::invalid(
                    "multistream_level_idx",
                    msdo.multistream_level_idx.as_u8(),
                )
                .at_frame(offset));
            }
        }
        if let Some(source) = points.frame_conflict(self.header, seq, coded, tiles, reserve) {
            return Err(operating_point_error(source));
        }
        Ok(())
    }

    pub(super) fn syntax_heap_bytes(&self) -> usize {
        self.info
            .retained_heap_bytes()
            .saturating_add(self.quantization_matrices.heap_bytes())
            .saturating_add(self.film_grain_heap_bytes())
            .saturating_add(self.metadata.heap_bytes)
            .saturating_add(self.timings.capacity() * size_of::<super::Av2RemovalTimeBinding>())
            .saturating_add(
                self.layer_selection()
                    .map_or(0, |s| s.retained_heap_bytes()),
            )
            .saturating_add(
                self.continuations.capacity()
                    * size_of::<(usize, Option<crate::frame::Av2Continuation>)>(),
            )
    }
}

// A short encoded tile can expand to a byte range and several syntax fields.
// Bound the accumulated allocations independently of the original OBU bytes.
#[derive(Default)]
struct FrameBudget(usize);

impl FrameBudget {
    fn charge(&mut self, bytes: usize) -> Result<(), Problem> {
        self.0 = self
            .0
            .checked_add(bytes)
            .filter(|&total| total <= super::Av2TemporalAssembler::MAX_UNIT_BYTES)
            .ok_or(Problem::UnitLimit)?;
        Ok(())
    }
}

#[derive(Default)]
struct Unit {
    // Summarize frame-bearing layers so orphan padding is diagnosed at
    // the padding OBU itself, even when it precedes the sequence header.
    frame_layers: u32,
    // A validated extraction can leave just the base declarations of
    // an otherwise empty X, even before another X in the same TU.
    extracted: bool,
    waiting_xlayers: u32,
    waiting_frame: Option<Av2ObuHeader>,
    // §7.3.9.1. Keys not available at the instant of the reference,
    // including those which a later refresh in this TU might replace.
    missing_keys: u32,
    frames: Vec<Av2CodedFrame>,
    frame_budget: FrameBudget,
    metadata_budget: metadata::Budget,
    global_metadata: Vec<Parameter>,
    frame_metadata: Vec<Parameter>,
    xlayer: Option<u8>,
    phase: HeaderOrder,
    first_kind: Option<Kind>,
    awaiting_access_frame: bool,
    key_layers: u8,
    output_hint: Option<i32>,
    prefix: Prefix,
    suffix: bool,
}

impl Unit {
    fn close_layer(&self) -> Result<(), Problem> {
        if self.prefix.layer.is_some() {
            return Err(Problem::ObuOrder);
        }
        if self.waiting_frame.is_some() || self.extracted && self.first_kind.is_none() {
            return Ok(());
        }
        if self.first_kind.is_none()
            || self
                .frames
                .last()
                .is_none_or(|f| f.output() == Av2Output::NotOutput)
        {
            return Err(Problem::MissingOutput);
        }
        Ok(())
    }

    fn enter(&mut self, x: u8) -> Result<(), Problem> {
        match self.xlayer {
            Some(prev) if prev == x => return Ok(()),
            Some(prev) if prev > x => return Err(Problem::ObuOrder),
            Some(_) => self.close_layer()?,
            None => {}
        }
        self.xlayer = Some(x);
        self.waiting_frame = None;
        self.phase = HeaderOrder::Start;
        self.first_kind = None;
        self.awaiting_access_frame = false;
        self.key_layers = 0;
        self.output_hint = None;
        self.suffix = false;
        Ok(())
    }

    fn advance(&mut self, order: HeaderOrder) -> Result<(), Problem> {
        if self.phase > order || (order == HeaderOrder::Msdo && self.phase == order) {
            return Err(Problem::ObuOrder);
        }
        self.phase = order;
        Ok(())
    }

    /// The ordinary §7.3.6 rules can be relaxed only for a prefix of
    /// non-output long-term keys supplied at random access (§7.3.9.1).
    /// Walk backwards so a later refresh cannot hide a displaced picture.
    /// Each key needs a distinct surviving slot, bounding the walk by the DPB.
    fn access_prefix(&self, h: Av2ObuHeader) -> Result<Option<u128>, Problem> {
        let Some(first) = self.first_kind else {
            return Ok(None);
        };
        let kind = h.obu_type;
        let prev = self.frames.last().expect("first frame in extended layer");
        let prev_m = prev.header.mlayer_id();
        let m = h.mlayer_id();
        let first_in_layer = prev_m < m;
        if !self.awaiting_access_frame
            && prev_m <= m
            && first_in_layer != (prev.output() == Av2Output::NotOutput)
            && leading(first) == leading(kind)
            && (!matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey)
                || (first_in_layer && first == kind))
        {
            return Ok(None);
        }
        if !random_access_kind(kind) {
            return Err(Problem::FrameOrder);
        }
        let mut closed = kind == Kind::ClosedLoopKey;
        let mut overwritten = 0u16;
        let mut required = 0u128;
        for frame in self
            .frames
            .iter()
            .rev()
            .take_while(|f| f.header.xlayer_id() == h.xlayer_id())
        {
            match frame.header.obu_type {
                Kind::ClosedLoopKey => closed = true,
                Kind::OpenLoopKey if !closed => {}
                _ => return Err(Problem::FrameOrder),
            }
            if frame.output() != Av2Output::NotOutput
                || frame
                    .output_transition
                    .is_none_or(|t| t.stored & !overwritten == 0)
            {
                return Err(Problem::FrameOrder);
            }
            let id = frame.info.long_term_id().ok_or(Problem::FrameOrder)?;
            required |= 1 << id;
            overwritten |= frame.info.refresh_mask().ok_or(Problem::FrameOrder)?;
        }
        Ok(Some(required))
    }

    fn continue_frame(
        &mut self,
        obus: &[Av2LocatedObu],
        record: &Av2LocatedObu,
        index: usize,
    ) -> Av2CodecResult<()> {
        let h = record.obu.header();
        let last = self
            .frames
            .last_mut()
            .filter(|last| {
                !self.suffix
                    && self.prefix.layer.is_none()
                    && same_layer(last.header, h)
                    && last.header.obu_type == h.obu_type
            })
            .ok_or_else(|| Problem::OrphanContinuation.at(record.offset))?;
        let offset = record.offset;
        if last.info.inactive()
            || last
                .tile_grid
                .zip(last.info.tile_groups.last())
                .is_some_and(|(grid, group)| group.tg_end + 1 == grid.tile_count())
        {
            return Err(Problem::TileRange.at(offset));
        }
        // The outer OBU parser already validated is_first_tile_group == 0.
        // Without the old DPB or MFH, §7.4.4 cannot recover a tile grid.
        // Keep the bytes with their actual frame, never synthesize a range.
        if last.is_discarded() && last.info.missing_reference_history() && last.tile_grid.is_none()
        {
            last.continuations.push((index, None));
            last.indices.end = index + 1;
            return Ok(());
        }
        let first = &obus[last.indices.start].obu;
        let group = Av2TileGroup::decode_wire_with(
            &mut ByteReader::new(record.obu.payload().clone()),
            Av2ContinuationContext {
                first,
                info: &last.info,
                group_index: last.info.tile_groups.len(),
                offset,
            },
        )
        .map_err(|e| match e {
            Av2CodecError::Assembly { .. } => e,
            _ => e.at_frame(offset),
        })?;
        last.continuations.push((index, group.continuation()));
        last.info.tile_groups.push(group);
        last.indices.end = index + 1;
        Ok(())
    }

    // Every previous picture is finalized exactly once, before the next
    // header consults the reference map or before this unit is delivered.
    fn finish_frame(
        &mut self,
        obus: &[Av2LocatedObu],
        parameters: &mut Parameters,
    ) -> Av2CodecResult<()> {
        let Some((frame, previous)) = self.frames.split_last_mut() else {
            return Ok(());
        };
        if frame.header.obu_type.is_tile_group()
            && !frame.info.inactive()
            && !frame.info.missing_reference_history()
            && !frame.info.has_all_tiles()
        {
            return Err(Problem::TileRange.at(obus[frame.indices.end - 1].offset));
        }
        let x = frame.header.xlayer_id();
        let first = previous.last().is_none_or(|p| p.header.xlayer_id() != x);
        parameters.bind_metadata(
            frame,
            first,
            &self.global_metadata,
            &self.frame_metadata,
            &mut self.metadata_budget,
        )?;
        self.frame_budget
            .charge(frame.syntax_heap_bytes())
            .map_err(|e| e.at(obus[frame.indices.end - 1].offset))?;
        parameters
            .routing
            .observe_frame(frame, obus[frame.indices.start].offset)?;
        // §7.4.4. A discarded leading picture has neither an output
        // transition nor a reference update, even in this temporary view.
        if frame.is_discarded() {
            return Ok(());
        }
        let layer = parameters.layer(x);
        if frame.info.ref_long_term_id.iter().any(|&id| {
            !layer
                .references
                .has_long_term(frame.config.syntax(), frame.header, id)
        }) {
            self.missing_keys |= 1 << x;
        }
        frame.output_transition = layer
            .references
            .output_transition(frame, first)
            .map_err(|e| e.at_frame(obus[frame.indices.start].offset))?;
        Ok(())
    }

    fn start_frame(
        &mut self,
        obus: &[Av2LocatedObu],
        index: usize,
        parameters: &mut Parameters,
    ) -> Av2CodecResult<()> {
        let record = &obus[index];
        let h = record.obu.header();
        let kind = h.obu_type;
        let err = |problem: Problem| problem.at(record.offset);
        if self.prefix.layer.is_some_and(|prev| !same_layer(prev, h)) {
            return Err(err(Problem::ObuOrder));
        }
        let imports = self.access_prefix(h).map_err(err)?;
        if matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey) {
            self.key_layers |= 1 << h.mlayer_id();
        }
        let layer = parameters.layer(h.xlayer_id());
        let content = self.prefix.content.map(|i| &obus[i]);
        let discard_leading = leading(kind) && layer.entry == Entry::OpenStart;
        let config = layer.activate(record, content, self.key_layers, discard_leading)?;
        // §6.4.1 limits a still CVS to one coded frame, even if a second
        // embedded layer could otherwise carry another immediate CLK.
        if self.first_kind.is_some() && config.syntax().prefix.still_picture {
            return Err(err(Problem::FrameOrder));
        }
        if self.first_kind.is_none() && !leading(kind) && kind != Kind::ClosedLoopKey {
            layer
                .references
                .check_open_references(config.syntax())
                .map_err(|e| e.at_frame(record.offset))?;
        }
        layer.references.bind_parameters(h, &config);
        let leading_history = layer.references.leading_context(discard_leading);
        let info = read_info(
            record,
            &config,
            leading_history.as_ref().unwrap_or(&layer.references),
            self.first_kind.is_none(),
        )?;
        if let Some(required) = imports {
            self.awaiting_access_frame = required & !info.declared_long_term_ids() != 0;
            if self.awaiting_access_frame {
                // A further hidden key can itself belong to the prefix.
                // It must be followed by a RAP naming every supplied ID.
                if info.output() != Av2Output::NotOutput || info.long_term_id().is_none() {
                    return Err(err(Problem::FrameOrder));
                }
            } else {
                self.first_kind = Some(kind);
            }
        }
        // §§7.3.3–4: multiple BRTs are permitted only for output frames.
        // Their prefix cannot be judged until the frame header is available.
        if info.output() == Av2Output::NotOutput
            && let Some(second) = self.prefix.timings.get(1)
        {
            return Err(Problem::ObuOrder.at(obus[second.obu_index].offset));
        }
        // §7.4.4 does not require pre-entry models for discarded pictures.
        // Preserve every available binding and still check its layer and planes.
        let film_grain = match info
            .fgm_id
            .map(|id| layer.bind_grain(record, config.syntax(), id))
            .transpose()
        {
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingFilmGrain(_),
                ..
            }) if discard_leading => None,
            other => other?,
        };
        let quantization_matrices = match parameters.bind_matrices(
            record,
            config.syntax(),
            &info,
            self.first_kind.is_none(),
        ) {
            Err(Av2CodecError::Assembly {
                problem: Problem::MissingQuantizationMatrix(_),
                ..
            }) if discard_leading => crate::quantizer::Bindings::unresolved(),
            other => other?,
        };
        let layer_selection = parameters
            .routing
            .activate(h, config.syntax(), record.offset)?;
        // §7.3.6 requires the same OrderHint across embedded output layers.
        if info.output() != Av2Output::NotOutput
            && let Some(hint) = info.display_order_hint()
            && self
                .output_hint
                .replace(hint)
                .is_some_and(|prev| prev != hint)
        {
            return Err(err(Problem::FrameOrder));
        }
        let coded = info.coded_size(
            config.syntax(),
            config.multi_frame().and_then(|o| o.multi_frame_header()),
        );
        let display_size = config.display_size(coded).map_err(err)?;
        let tile_grid = info.tile_info.as_ref().map(|t| t.grid());
        self.first_kind.get_or_insert(kind);
        let prefix = std::mem::take(&mut self.prefix);
        self.frame_metadata = prefix.metadata;
        let timings = prefix.timings;
        self.suffix = false;
        let frame = Av2CodedFrame {
            step: if discard_leading {
                Av2DecodeStep::DiscardLeading
            } else {
                Av2DecodeStep::Continue
            },
            header: h,
            indices: index..index + 1,
            config,
            info,
            after_long_term_prefix: imports.is_some() && !self.awaiting_access_frame,
            output_transition: None,
            quantization_matrices,
            film_grain,
            layer_selection,
            metadata: Default::default(),
            timings,
            display_size,
            tile_grid,
            continuations: Vec::new(),
        };
        frame.validate_levels(coded, &parameters.operating_points, record.offset)?;
        self.frames.push(frame);
        Ok(())
    }

    // §7.4.6 skips the entire coded extended layer, including its local
    // parameters. Check only framing that does not require its missing
    // decoder state. A continuation must never attach to a running stream.
    fn wait_for_access(&mut self, record: &Av2LocatedObu) -> Result<(), Problem> {
        let h = record.obu.header();
        let previous = self.waiting_frame;
        if record.obu.starts_frame() {
            if self.prefix.layer.is_some_and(|p| !same_layer(p, h)) {
                return Err(Problem::ObuOrder);
            }
            self.prefix = Prefix::default();
            self.waiting_frame = Some(h);
            self.suffix = false;
        } else if h.obu_type.is_frame() {
            if self.suffix
                || self.prefix.layer.is_some()
                || !previous.is_some_and(|p| p.obu_type == h.obu_type && same_layer(p, h))
            {
                return Err(Problem::OrphanContinuation);
            }
        } else if record.obu.metadata_is_suffix() == Some(true) {
            if self.prefix.layer.is_some() || !previous.is_some_and(|p| same_layer(p, h)) {
                return Err(Problem::ObuOrder);
            }
            self.suffix = true;
        } else {
            self.prefix
                .add(h, previous.is_none_or(|p| p.mlayer_id() != h.mlayer_id()))?;
        }
        Ok(())
    }

    fn accept(
        &mut self,
        obus: &[Av2LocatedObu],
        index: usize,
        record: &Av2LocatedObu,
        parameters: &mut Parameters,
    ) -> Av2CodecResult<()> {
        let h = record.obu.header();
        let x = h.xlayer_id();
        let kind = h.obu_type;
        let err = |problem: Problem| problem.at(record.offset);
        let global = x == GLOBAL_XLAYER_ID;
        let waiting = self.waiting_xlayers & (1 << x) != 0;
        if !global && !waiting {
            parameters.layer(x).observe(h, record.offset).map_err(err)?;
        }
        if matches!(kind, Kind::Reserved(_)) || (global && kind == Kind::Padding) {
            return Ok(());
        }
        if !global {
            if kind == Kind::Padding
                && !waiting
                && !self.extracted
                && self.frame_layers & (1 << x) == 0
            {
                return Err(err(Problem::LayerDependency));
            }
            self.enter(x).map_err(err)?;
            // §§7.3.6–7: non-global padding must belong to a coded extended
            // layer in ascending order, with at least one output. It has no
            // effect on the relative order of that layer's other OBUs.
            if kind == Kind::Padding {
                return Ok(());
            }
        } else if self.xlayer.is_some() {
            return Err(err(Problem::ObuOrder));
        }
        let order = match kind {
            Kind::Msdo => HeaderOrder::Msdo,
            Kind::LayerConfigurationRecord => HeaderOrder::Layer,
            Kind::OperatingPointSet => HeaderOrder::OperatingPoint,
            Kind::AtlasSegment => HeaderOrder::Atlas,
            Kind::MetadataGroup | Kind::MetadataShort
                if global && record.obu.metadata_is_suffix() == Some(false) =>
            {
                HeaderOrder::Metadata
            }
            Kind::SequenceHeader => HeaderOrder::Sequence,
            _ if global => return Err(err(Problem::ObuOrder)),
            _ => HeaderOrder::Frames,
        };
        self.advance(order).map_err(err)?;
        if waiting {
            if order == HeaderOrder::Frames {
                self.wait_for_access(record).map_err(err)?;
            }
            return Ok(());
        }
        parameters.routing.define(record, false)?;
        match order {
            HeaderOrder::Metadata => {
                self.global_metadata.push(metadata::capture(record));
                return Ok(());
            }
            HeaderOrder::Sequence => return parameters.layer(x).store_sequence(record),
            HeaderOrder::OperatingPoint => {
                let set = record.obu.operating_point_set().expect("validated OPS");
                return parameters
                    .operating_points
                    .apply(h, set, record.offset)
                    .map_err(|e| e.at_frame(record.offset));
            }
            HeaderOrder::Frames => {}
            _ => return Ok(()),
        }
        if kind.is_frame() {
            if record.obu.starts_frame() {
                self.finish_frame(obus, parameters)?;
                return self.start_frame(obus, index, parameters);
            }
            return self.continue_frame(obus, record, index);
        }
        if record.obu.metadata_is_suffix() == Some(true) {
            if self.prefix.layer.is_some()
                || self.frames.last().is_none_or(|f| !same_layer(f.header, h))
            {
                return Err(err(Problem::ObuOrder));
            }
            self.suffix = true;
            self.frame_metadata.push(metadata::capture(record));
            return Ok(());
        }
        let first = self
            .frames
            .last()
            .is_none_or(|f| f.header.xlayer_id() != x || f.header.mlayer_id() != h.mlayer_id());
        self.prefix.add(h, first).map_err(err)?;
        match kind {
            Kind::MetadataShort | Kind::MetadataGroup => {
                self.prefix.metadata.push(metadata::capture(record));
            }
            Kind::ContentInterpretation => self.prefix.content = Some(index),
            Kind::BufferRemovalTiming => {
                let timing = record
                    .obu
                    .buffer_removal_timing()
                    .expect("validated removal timing");
                let operating_points = parameters
                    .operating_points
                    .validate_timing(h, timing)
                    .map_err(|e| e.at_frame(record.offset))?;
                self.prefix.timings.push(super::Av2RemovalTimeBinding {
                    obu_index: index,
                    operating_points,
                });
            }
            Kind::QuantizationMatrix => parameters
                .layer(x)
                .matrices
                .store(record, super::config::Origin::InBand)?,
            Kind::FilmGrain => parameters
                .layer(x)
                .store_grain(record, &mut self.prefix.grain_updates)?,
            Kind::MultiFrameHeader => parameters.layer(x).store_multi(record)?,
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn random_access_kind(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::ClosedLoopKey | Kind::OpenLoopKey | Kind::RasFrame
    )
}

// §7.4.1 step 3.3 tests the whole coded extended layer unit for RAS.
// §§7.3.3–6 allow hidden frames and a lower layer's output (including
// a regular SEF) before RAS. On a fresh DPB the caller requires every
// reference to resolve, so only pictures from this TU are available.
fn starts_at_access(group: &[Av2CodedFrame]) -> bool {
    random_access_kind(group[0].header.obu_type)
        || group
            .iter()
            .find(|f| {
                !matches!(
                    f.header.obu_type,
                    Kind::RegularTileGroup
                        | Kind::RegularSef
                        | Kind::BridgeFrame
                        | Kind::RegularTip
                )
            })
            .is_some_and(|f| f.header.obu_type == Kind::RasFrame)
}

/// §7.4.6 applies the leading-picture rule independently to each stream.
/// Keep stream-local restart decisions even if other streams retain history.
fn classify(
    parameters: &mut Parameters,
    obus: &[Av2LocatedObu],
    frames: &mut [Av2CodedFrame],
    missing_keys: u32,
) -> (Av2RandomAccess, Av2DecodeStep) {
    if frames.is_empty() {
        return (Av2RandomAccess::NotSignalled, Av2DecodeStep::Continue);
    }
    if frames.iter().all(Av2CodedFrame::is_discarded) {
        return (Av2RandomAccess::NotSignalled, Av2DecodeStep::DiscardLeading);
    }
    let signalled = frames.iter().any(|f| random_access_kind(f.header.obu_type));
    // A RAS can keep the current CI in sequential decoding. A cold start
    // cannot obtain an earlier in-band declaration from this TU (§7.3.8.1).
    let mut local_content = [0u8; GLOBAL_XLAYER_ID as usize];
    let mut prior = 0u32;
    if signalled {
        for o in obus {
            let h = o.obu.header();
            if h.obu_type == Kind::ContentInterpretation {
                local_content[usize::from(h.xlayer_id())] |= 1 << h.mlayer_id();
            }
            if metadata::unresolved(&o.obu) {
                prior |= if h.xlayer_id() == GLOBAL_XLAYER_ID {
                    u32::MAX
                } else {
                    1 << h.xlayer_id()
                };
            }
        }
    }
    let mut non_closed = 0u32;
    let mut present = 0u32;
    let mut complete = signalled;
    for group in frames.chunk_by_mut(|a, b| a.header.xlayer_id() == b.header.xlayer_id()) {
        let first = &group[0];
        if first.is_discarded() {
            complete = false;
            continue;
        }
        let x = first.header.xlayer_id();
        let bit = 1 << x;
        present |= bit;
        let layer = parameters.layer(x);
        if signalled
            && group.iter().any(|frame| {
                frame.quantization_matrices.requires_prior
                    || frame.metadata.requires_prior
                    || !frame.config.content_is_external()
                        && frame.config.content_obu().is_some_and(|ci| {
                            let h = ci.header();
                            local_content[usize::from(h.xlayer_id())] & (1 << h.mlayer_id()) == 0
                        })
            })
        {
            prior |= bit;
        }
        let ready = signalled
            && prior & bit == 0
            && first.info.has_all_tiles()
            && group
                .iter()
                .all(|f| f.info.header_bits().is_some() && !f.info.missing_reference_history());
        // §§7.4.4–5. Check even keys that the RAP retains for a later
        // picture. A supplied hidden key can itself be the first frame.
        let closed = first.header.obu_type == Kind::ClosedLoopKey;
        // A hidden CLK may itself be an import for a later OLK. Its
        // presence cannot supply an ID unavailable to the target layer.
        let keys_available = missing_keys & bit == 0;
        let cold =
            ready && layer.entry == Entry::Fresh && keys_available && starts_at_access(group);
        let restart = closed && keys_available || cold;
        if cold && !closed {
            non_closed |= bit;
        }
        // §7.3.9.1. The first key determines the physical entry kind,
        // but the access frame following the imports controls leading TUs.
        let target = group
            .iter()
            .rfind(|f| f.after_long_term_prefix)
            .unwrap_or(first);
        layer.entry = if cold && target.header.obu_type == Kind::OpenLoopKey {
            Entry::OpenStart
        } else {
            Entry::Sequential
        };
        if restart {
            group[0].step = Av2DecodeStep::Restart;
        }
        complete &= ready && restart;
    }
    if complete
        && parameters
            .routing
            .all_active_streams_restart(non_closed, present)
    {
        let access = if non_closed == 0 {
            Av2RandomAccess::Closed
        } else {
            Av2RandomAccess::OpenOrSwitch
        };
        return (access, Av2DecodeStep::Restart);
    }
    let first = &frames[0];
    let access = if !signalled {
        Av2RandomAccess::NotSignalled
    } else if prior == 0
        && frames
            .iter()
            .all(|f| f.header.xlayer_id() == first.header.xlayer_id())
        && frames
            .iter()
            .any(|f| matches!(f.header.obu_type, Kind::OpenLoopKey | Kind::RasFrame))
    {
        Av2RandomAccess::OpenOrSwitch
    } else {
        Av2RandomAccess::RequiresContext
    };
    (access, Av2DecodeStep::Continue)
}

pub(super) fn assemble(
    obus: Vec<Av2LocatedObu>,
    encoded_len: usize,
    parameters: &mut Parameters,
    random_entry: bool,
    extraction: Option<super::selection::Extraction<'_>>,
) -> Av2CodecResult<Av2TemporalUnit> {
    // §7.4.1 includes RAS preceded by a non-output frame. Resolve HLS
    // before accepting this TU's parameters, independently per extended
    // layer because access points need not be aligned (§7.4.6).
    // An MSDO can be reassigned at an access point in an omitted X
    // (§7.3.2). The original TU controls routing and leading-only
    // namespaces. Only retained frames can start local reconstruction.
    let boundaries = extraction.map_or(obus.as_slice(), |view| view.original.obus());
    let renamed = parameters.routing.prepare_temporal_unit(boundaries)?;
    let ends_previous_multistream = parameters.routing.ends_multistream();
    if ends_previous_multistream {
        parameters.end_multistream()?;
    } else if !renamed.is_empty() {
        parameters.remap_streams(&renamed);
    }
    let active = random_entry.then(|| parameters.started_layers());
    let mut unit = Unit {
        extracted: extraction.is_some(),
        waiting_xlayers: parameters.routing.enter_temporal_unit(active),
        ..Unit::default()
    };
    let mut started = [false; GLOBAL_XLAYER_ID as usize];
    let mut has_leading = false;
    for record in obus.iter().filter(|r| r.obu.starts_frame()) {
        let h = record.obu.header();
        let x = h.xlayer_id();
        if unit.waiting_xlayers & (1 << x) != 0 {
            continue;
        }
        has_leading |= leading(h.obu_type);
        if unit.frame_layers & (1 << x) == 0 {
            parameters.layer(x).begin_temporal_unit(leading(h.obu_type));
        }
        unit.frame_layers |= 1 << x;
        if random_access_kind(h.obu_type) && !std::mem::replace(&mut started[usize::from(x)], true)
        {
            parameters.random_access(x, h.obu_type)?;
        }
    }
    // Even an empty projection can retain global or base declarations.
    // Preserve their original availability and leading-only lifetime.
    // Omitted accesses do not reset selected references or mark an
    // absent layer as present for metadata or output.
    if let Some(view) = extraction {
        for group in view.original.extended_layers() {
            let h = group[0].header;
            let x = h.xlayer_id();
            has_leading |= leading(h.obu_type);
            if unit.frame_layers & (1 << x) == 0 {
                parameters.layer(x).begin_temporal_unit(leading(h.obu_type));
            }
            if !started[usize::from(x)]
                && group.iter().any(|f| random_access_kind(f.header.obu_type))
            {
                parameters.operating_points.random_access(x);
            }
        }
    }
    parameters.operating_points.begin_temporal_unit(has_leading);
    let explicit = obus
        .first()
        .is_some_and(|r| r.obu.header().obu_type == Kind::TemporalDelimiter);
    let mut metadata_updates = false;
    for (index, record) in obus.iter().enumerate().skip(usize::from(explicit)) {
        metadata_updates |= record.obu.metadata().is_some()
            && unit.waiting_xlayers & (1 << record.obu.header().xlayer_id()) == 0;
        unit.accept(&obus, index, record, parameters)?;
    }
    // A full input TU always requires an output. Annex F.3.2 can remove
    // every frame, leaving only the original delimiter and retained HLS.
    unit.close_layer()
        .map_err(|problem| problem.at(obus.last().expect("delimiter or prefix").offset))?;
    unit.finish_frame(&obus, parameters)?;
    // Each extended layer has a single active sequence. Validate its
    // dependencies only once, after the complete key-layer set is known.
    let mut checked = 0u32;
    for frame in &unit.frames {
        let x = frame.header.xlayer_id();
        if checked & (1 << x) != 0 {
            continue;
        }
        checked |= 1 << x;
        let points = &parameters.operating_points;
        let conflict = points
            .sequence_conflict(x, frame.config.syntax())
            .map(|(source, _)| source)
            .or_else(|| {
                // §7.3.6 checks every point against the complete coded
                // layer, including keys retained only by a different point.
                let frames =
                    extraction.map_or(unit.frames.as_slice(), |view| view.original.frames());
                points.key_frame_conflict(x, frames.iter().map(Av2CodedFrame::header))
            });
        if let Some(source) = conflict {
            return Err(operating_point_error(source));
        }
    }
    parameters
        .operating_points
        .activate_external_models(checked)?;
    let (mut random_access, decode_step) =
        classify(parameters, &obus, &mut unit.frames, unit.missing_keys);
    if random_entry {
        let declared = parameters.routing.declared_layers();
        // Before the first RAP the cut may lack even the declaration.
        // Once a stream has started, require proof that every waiting X
        // belongs to the same multistream (§7.3.1).
        let unknown = unit.waiting_xlayers & !declared.unwrap_or_default();
        if unknown != 0 && (declared.is_some() || active != Some(0) || !unit.frames.is_empty()) {
            let bad = obus
                .iter()
                .find(|r| unknown & (1 << r.obu.header().xlayer_id()) != 0)
                .expect("waiting layer has a frame");
            return Err(Problem::LayerDependency.at(bad.offset));
        }
        // A decoder can start the admitted subset without the TU being
        // an independent entry for every stream, including absent ones.
        if random_access != Av2RandomAccess::NotSignalled
            && declared.is_some_and(|mask| mask & !unit.frame_layers != 0)
        {
            random_access = Av2RandomAccess::RequiresContext;
        }
    }
    parameters.routing.finish_temporal_unit()?;
    parameters.finish_metadata(unit.frame_layers, &unit.global_metadata, metadata_updates)?;
    // Each OPS header precedes the pictures it governs. Snapshot the
    // surviving colours once per TU, without retaining the whole OPS bank.
    let mut colors = Vec::new();
    for color in parameters.operating_points.colors(unit.frame_layers) {
        if extraction.is_some_and(|view| view.source != color.source) {
            continue;
        }
        unit.frame_budget
            .charge(size_of_val(&color).saturating_add(color.retained_heap_bytes()))
            .map_err(|e| e.at(color.source.set.offset))?;
        colors.push(color);
    }
    let frames = unit.frames;
    Ok(Av2TemporalUnit {
        previous: None,
        decode_step,
        ends_previous_multistream,
        waiting_xlayers: unit.waiting_xlayers,
        position: super::Av2AssemblyPosition(parameters.routing.multistream_config().into()),
        obus,
        frames,
        operating_point_colors: colors.into_boxed_slice(),
        encoded_len,
        random_access,
    })
}

#[test]
fn frame_budget_rejects_excess_and_overflow_without_charging() {
    let mut budget = FrameBudget::default();
    let limit = super::Av2TemporalAssembler::MAX_UNIT_BYTES;
    budget.charge(limit - 1).unwrap();
    assert_eq!(budget.charge(2), Err(Problem::UnitLimit));
    assert_eq!(budget.charge(usize::MAX), Err(Problem::UnitLimit));
    budget.charge(1).unwrap();
    assert_eq!(budget.charge(1), Err(Problem::UnitLimit));
    assert_eq!(budget.0, limit);
}
