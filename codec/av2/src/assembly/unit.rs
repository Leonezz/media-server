//! Ordering and resolution of one delimited TU (AV2 §§7.3.3–7.3.8).

use super::{
    Av2AssemblyError as Problem, Av2CodedFrame, Av2FrameConfig, Av2LocatedObu, Av2Output,
    Av2RandomAccess, Av2TemporalUnit, config::Parameters,
};
use crate::{
    errors::Av2CodecResult,
    frame::{Av2Continuation, Av2FrameContext, Av2FrameInfo},
    obu::{Av2ObuHeader, Av2ObuType as Kind, GLOBAL_XLAYER_ID},
    seq::MAX_SEQ_NUM,
};
use wire_codec::{ByteReader, WireInspectWith};

fn same_layer(a: Av2ObuHeader, b: Av2ObuHeader) -> bool {
    a.xlayer_id() == b.xlayer_id()
        && a.mlayer_id() == b.mlayer_id()
        && a.tlayer_id() == b.tlayer_id()
}

fn leading(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::LeadingTileGroup | Kind::LeadingSef | Kind::LeadingTip
    )
}

fn read_info(record: &Av2LocatedObu, config: &Av2FrameConfig) -> Av2CodecResult<Av2FrameInfo> {
    let offset = record.offset;
    let kind = record.obu.header().obu_type;
    Av2FrameInfo::decode_wire_with(
        &mut ByteReader::new(record.obu.payload().clone()),
        Av2FrameContext {
            kind,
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
    layer: Option<Av2ObuHeader>,
    order: PrefixOrder,
    timing: bool,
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
            Kind::BufferRemovalTiming => {
                if self.timing {
                    return Err(Problem::ObuOrder);
                }
                self.timing = true;
                PrefixOrder::Other
            }
            Kind::QuantizationMatrix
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

// §7.3.6 only constrains repetitions of the activated ID. Keep the first
// conflicting source location until the direct or MFH reference is resolved.
#[derive(Default, Clone, Copy)]
enum Definition<'a> {
    #[default]
    Absent,
    Seen(&'a [u8]),
    Conflict(usize),
}

#[derive(Default)]
struct Unit<'a> {
    definitions: [Definition<'a>; MAX_SEQ_NUM as usize],
    frames: Vec<Av2CodedFrame>,
    xlayer: Option<u8>,
    phase: HeaderOrder,
    first_kind: Option<Kind>,
    output_hint: Option<u16>,
    prefix: Prefix,
    suffix: bool,
}

impl<'a> Unit<'a> {
    fn close_layer(&self) -> Result<(), Problem> {
        if self.prefix.layer.is_some() {
            return Err(Problem::ObuOrder);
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
        self.definitions.fill(Definition::Absent);
        self.phase = HeaderOrder::Start;
        self.first_kind = None;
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

    fn continue_frame(&mut self, record: &Av2LocatedObu, index: usize) -> Av2CodecResult<()> {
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
        if last.tile_grid.is_some_and(|grid| {
            last.continuations.len() + 1 >= usize::from(grid.tile_count())
                || last
                    .continuations
                    .last()
                    .is_some_and(|(_, c)| c.is_some_and(|v| v.tg_end + 1 == grid.tile_count()))
        }) {
            return Err(Problem::TileRange.at(offset));
        }
        let continuation = if record
            .obu
            .frame_header()
            .is_some_and(|p| p.frame_header_present_flag == Some(true))
        {
            if !last.info.matches_copy(read_info(record, &last.config)?) {
                return Err(Problem::HeaderCopyMismatch.at(offset));
            }
            None
        } else if let Some(grid) = last.tile_grid {
            let value = Av2Continuation::decode_wire_with(
                &mut ByteReader::new(record.obu.payload().clone()),
                (h.obu_type, grid),
            )
            .map_err(|error| error.at_frame(offset))?;
            if usize::from(value.tg_start) <= last.continuations.len()
                || last
                    .continuations
                    .last()
                    .is_some_and(|(_, c)| c.is_some_and(|v| v.tg_end + 1 != value.tg_start))
            {
                return Err(Problem::TileRange.at(offset));
            }
            Some(value)
        } else {
            None
        };
        last.continuations.push((index, continuation));
        last.indices.end = index + 1;
        Ok(())
    }

    fn start_frame(
        &mut self,
        record: &Av2LocatedObu,
        index: usize,
        parameters: &mut Parameters,
    ) -> Av2CodecResult<()> {
        let h = record.obu.header();
        let kind = h.obu_type;
        let err = |problem: Problem| problem.at(record.offset);
        if self.prefix.layer.is_some_and(|prev| !same_layer(prev, h)) {
            return Err(err(Problem::ObuOrder));
        }
        if let Some(first) = self.first_kind {
            let prev = self.frames.last().expect("first frame in extended layer");
            let prev_m = prev.header.mlayer_id();
            let m = h.mlayer_id();
            let first_in_layer = prev_m < m;
            if prev_m > m
                || first_in_layer == (prev.output() == Av2Output::NotOutput)
                || leading(first) != leading(kind)
                || (matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey)
                    && (!first_in_layer || first != kind))
            {
                return Err(err(Problem::FrameOrder));
            }
        }
        let config = parameters.layer(h.xlayer_id()).activate(record)?;
        if let Definition::Conflict(offset) =
            self.definitions[usize::from(config.syntax().prefix.seq_header_id)]
        {
            return Err(Problem::SequenceChange.at(offset));
        }
        let info = read_info(record, &config)?;
        // §7.3.6 requires the same OrderHint across embedded output layers.
        // A differing known low part disproves equality. Matching low parts
        // alone cannot establish a full decoder-derived order hint.
        if info.output() != Av2Output::NotOutput
            && let Some(hint) = info.order_hint.or(info.sef_order_hint)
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
        let tile_grid = if kind.is_tile_group() {
            let intra = matches!(kind, Kind::ClosedLoopKey | Kind::OpenLoopKey)
                || info.frame_is_inter == Some(false);
            coded.and_then(|(w, h)| config.syntax().fixed_tile_grid(w, h, intra))
        } else {
            None
        };
        self.first_kind.get_or_insert(kind);
        self.prefix = Prefix::default();
        self.suffix = false;
        self.frames.push(Av2CodedFrame {
            header: h,
            indices: index..index + 1,
            config,
            info,
            display_size,
            tile_grid,
            continuations: Vec::new(),
        });
        Ok(())
    }

    fn accept(
        &mut self,
        index: usize,
        record: &'a Av2LocatedObu,
        parameters: &mut Parameters,
    ) -> Av2CodecResult<()> {
        let h = record.obu.header();
        let x = h.xlayer_id();
        let kind = h.obu_type;
        let err = |problem: Problem| problem.at(record.offset);
        if matches!(kind, Kind::Padding | Kind::Reserved(_)) {
            return Ok(());
        }
        let global = x == GLOBAL_XLAYER_ID;
        if !global {
            self.enter(x).map_err(err)?;
            parameters.layer(x).observe(h);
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
        match order {
            HeaderOrder::Sequence => {
                let id = record
                    .obu
                    .sequence_header()
                    .expect("sequence OBU")
                    .seq_header_id;
                let definition = &mut self.definitions[usize::from(id)];
                let payload = record.obu.payload().as_ref();
                match definition {
                    Definition::Absent => *definition = Definition::Seen(payload),
                    Definition::Seen(old) if *old != payload => {
                        *definition = Definition::Conflict(record.offset)
                    }
                    _ => {}
                }
                return parameters.layer(x).store_sequence(record);
            }
            HeaderOrder::Frames => {}
            _ => return Ok(()),
        }
        if kind.is_frame() {
            if record.obu.starts_frame() {
                return self.start_frame(record, index, parameters);
            }
            return self.continue_frame(record, index);
        }
        if record.obu.metadata_is_suffix() == Some(true) {
            if self.prefix.layer.is_some()
                || self.frames.last().is_none_or(|f| !same_layer(f.header, h))
            {
                return Err(err(Problem::ObuOrder));
            }
            self.suffix = true;
            return Ok(());
        }
        let first = self
            .frames
            .last()
            .is_none_or(|f| f.header.xlayer_id() != x || f.header.mlayer_id() != h.mlayer_id());
        self.prefix.add(h, first).map_err(err)?;
        if kind == Kind::MultiFrameHeader {
            parameters.layer(x).store_multi(record)?;
        }
        Ok(())
    }
}

fn classify(obus: &[Av2LocatedObu], frames: &[Av2CodedFrame]) -> Av2RandomAccess {
    let first = &frames[0];
    let kind = first.header.obu_type;
    if matches!(kind, Kind::OpenLoopKey | Kind::RasFrame) {
        return Av2RandomAccess::OpenOrSwitch;
    }
    if kind != Kind::ClosedLoopKey {
        return Av2RandomAccess::NotSignalled;
    }
    // No proof of inter-stream constraints, external film-grain dependencies
    // or reference-slot state. Never promote those cases to a closed access point.
    if first.header.xlayer_id() != 0
        || first.config.syntax().prefix.max_mlayer_id != 0
        || first.config.syntax().film_grain_params_present
        || frames.len() != 1
        || first.info.tile_group_payload.is_none()
        || first.tile_grid.is_none_or(|grid| grid.tile_count() != 1)
        || obus.iter().any(|o| {
            // A cancellation has no type-specific payload. For other units
            // this layer has checked the envelope, not the nested semantics.
            o.obu
                .metadata()
                .is_some_and(|m| m.units.iter().any(|u| u.payload.is_some()))
                || matches!(
                    o.obu.header().obu_type,
                    Kind::Msdo
                        | Kind::LayerConfigurationRecord
                        | Kind::AtlasSegment
                        | Kind::FilmGrain
                        | Kind::QuantizationMatrix
                )
        })
    {
        return Av2RandomAccess::RequiresContext;
    }
    Av2RandomAccess::Closed
}

pub(super) fn assemble(
    obus: Vec<Av2LocatedObu>,
    encoded_len: usize,
    parameters: &mut Parameters,
) -> Av2CodecResult<Av2TemporalUnit> {
    // Determine CVS boundaries *before* loading this unit's parameter OBUs.
    // A changed sequence is legal before its activating CLK, never mid-CVS.
    let mut started = [false; GLOBAL_XLAYER_ID as usize];
    for record in &obus {
        if record.obu.starts_frame() {
            let h = record.obu.header();
            let x = h.xlayer_id();
            if !std::mem::replace(&mut started[usize::from(x)], true)
                && h.obu_type == Kind::ClosedLoopKey
            {
                parameters.start_sequence(x);
            }
        }
    }
    let mut unit = Unit::default();
    let explicit = obus
        .first()
        .is_some_and(|r| r.obu.header().obu_type == Kind::TemporalDelimiter);
    for (index, record) in obus.iter().enumerate().skip(usize::from(explicit)) {
        unit.accept(index, record, parameters)?;
    }
    unit.close_layer()
        .map_err(|problem| problem.at(obus.last().expect("delimiter").offset))?;
    for frame in &unit.frames {
        if let Some(grid) = frame.tile_grid
            && let Some((index, Some(last))) = frame.continuations.last()
            && last.tg_end + 1 != grid.tile_count()
        {
            return Err(Problem::TileRange.at(obus[*index].offset));
        }
    }
    let frames = unit.frames;
    let random_access = classify(&obus, &frames);
    Ok(Av2TemporalUnit {
        obus,
        frames,
        encoded_len,
        random_access,
    })
}
