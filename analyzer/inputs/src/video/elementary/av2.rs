//! Contextual inspection of indexed AV2 OBUs. The selected parameters
//! and the pre-frame reference state are those committed at ingestion.

use super::{
    Av2Obu, Bytes, IndexedUnit, SubUnit, SubUnitId, SubUnitKind, Trace, codecs, t, trace, u,
};
use crate::{
    AnalysisSession, MediaFrame,
    ingest::elementary::{FrameSyntax, assemblies},
};
use codec_av2::{
    assembly::Av2TemporalAssembler,
    frame::{
        Av2ContinuationContext, Av2FrameContext, Av2FrameInfo, Av2FrameObu, Av2ObuContext,
        Av2ObuContexts, Av2ReferenceState, Av2TileGroup,
    },
    obu::{Av2ObuHeader, Av2ObuStream, Av2ObuType},
};
use std::ops::Range;
use wire_codec::{ByteReader, SyntaxDiagnostic, WireDecode, WireInspect, WireInspectWith};

const MISSING_ASSEMBLY: &str = "AV2 frame has no committed assembly";
const MISSING_HISTORY: &str = "AV2 reference history is unavailable for this frame";
const MISSING_GROUP: &str = "AV2 continuation has no usable first tile group";
const INVALID_SOURCE: &str = "AV2 context source disagrees with the indexed picture";

fn frame_bearing(unit: &SubUnit) -> bool {
    matches!(unit.kind, SubUnitKind::Tagged { schema: u::AV2_OBU, code }
        if Av2ObuType::try_from(code).is_ok_and(Av2ObuType::is_frame))
}

pub(super) fn trace_unresolved(raw: Bytes) -> Trace {
    let len = raw.len();
    let report = Av2Obu::inspect_bytes(raw);
    let needs_context = report
        .parsed
        .as_ref()
        .is_ok_and(|obu| obu.header().obu_type.is_frame());
    let result = trace(report);
    if needs_context {
        explain(result, MISSING_ASSEMBLY.to_owned(), 0..len)
    } else {
        result
    }
}

pub(super) fn trace_stream_unresolved(raw: Bytes) -> Trace {
    let report = Av2ObuStream::inspect_bytes(raw);
    let affected = report.parsed.as_ref().ok().and_then(|stream| {
        let mut start = 0;
        for obu in &stream.obus {
            let end = start + obu.encoded_len();
            if obu.header().obu_type.is_frame() {
                return Some(start..end);
            }
            start = end;
        }
        None
    });
    let result = trace(report);
    if let Some(range) = affected {
        explain(result, MISSING_ASSEMBLY.to_owned(), range)
    } else {
        result
    }
}

pub(super) fn trace_av2_indexed(raw: Bytes, ctx: IndexedUnit<'_>) -> Trace {
    if !frame_bearing(ctx.unit) {
        return trace(Av2Obu::inspect_bytes(raw));
    }
    let inspected = Picture::load(ctx).and_then(|mut picture| match picture.context(ctx)? {
        Av2ObuContext::Frame(context) => {
            let report = Av2FrameObu::<Av2FrameInfo>::inspect_bytes_with(raw.clone(), context);
            let missing = report
                .parsed
                .as_ref()
                .is_ok_and(|v| v.syntax.missing_reference_history());
            let result = trace(report);
            Ok(if missing {
                explain(result, MISSING_HISTORY.to_owned(), 0..raw.len())
            } else {
                result
            })
        }
        Av2ObuContext::Continuation(context) => Ok(trace(
            Av2FrameObu::<Av2TileGroup>::inspect_bytes_with(raw.clone(), context),
        )),
    });
    match inspected {
        Ok(result) => result,
        Err(reason) => {
            // Retain the physical envelope and bounded prefix. A corrupt OBU
            // carries a more precise error than the resulting missing context.
            explain(
                trace(Av2Obu::inspect_bytes(raw.clone())),
                reason,
                0..raw.len(),
            )
        }
    }
}

// A physically valid OBU may be only partially interpretable. Attach the
// missing dependency to its affected bits without reporting framing damage.
fn explain((mut tree, error): Trace, message: String, range: Range<usize>) -> Trace {
    if error.is_none()
        && !tree.output_budget_exhausted
        && let Some(node) = tree
            .nodes
            .iter()
            .find(|n| {
                (n.is_opaque() || n.name() == "frame_to_show_map_idx")
                    && range.contains(&n.span.byte_range().start)
            })
            .or_else(|| tree.root())
    {
        let diagnostic = SyntaxDiagnostic {
            node_id: node.id,
            span: node.span,
            message,
        };
        tree.diagnostics.push(diagnostic);
    }
    (tree, error)
}

fn source(ctx: IndexedUnit<'_>, unit: &SubUnit, limit: usize) -> Result<Bytes, String> {
    let owner = ctx.session.frame(unit.frame_id).ok_or(INVALID_SOURCE)?;
    if unit.id >= ctx.unit.id
        || owner.track_id != ctx.frame.track_id
        || owner.codec != codecs::AV2
        || unit.inspect_target != t::AV2_OBU
        || owner.sub_units.binary_search(&unit.id).is_err()
    {
        return Err(INVALID_SOURCE.to_owned());
    }
    ctx.session
        .source
        .gather_bytes(ctx.session.unit_ranges(unit), limit)
        .map_err(|e| e.to_string())
}

fn parameter(ctx: IndexedUnit<'_>, first: SubUnitId, id: SubUnitId) -> Result<Av2Obu, String> {
    if id >= first {
        return Err(INVALID_SOURCE.to_owned());
    }
    let unit = ctx
        .session
        .sub_unit(id)
        .ok_or("Missing AV2 parameter OBU")?;
    let raw = source(ctx, unit, Av2TemporalAssembler::MAX_PARAMETER_BYTES)?;
    Av2Obu::decode_exact(raw).map_err(|e| e.to_string())
}

struct Picture {
    coded: Range<usize>,
    header: Av2ObuHeader,
    sequence: Av2Obu,
    multi_frame: Option<Av2Obu>,
    references: Av2ReferenceState,
    first_picture_in_tu: bool,
    replay: Option<Box<Replay>>,
}

impl Picture {
    fn load(ctx: IndexedUnit<'_>) -> Result<Self, String> {
        let index = assemblies(ctx.session).ok_or(MISSING_ASSEMBLY)?;
        let position = ctx.unit.id.0 as usize;
        // Frames in a TU are ordered by extended layer, with no interleaving.
        // A direct search also bounds inspection of many hidden frames in one TU.
        let frames = index.frames();
        let at = frames.partition_point(|f| f.coded.end <= position);
        let frame = frames
            .get(at)
            .filter(|f| f.coded.contains(&position))
            .ok_or(MISSING_ASSEMBLY)?;
        let FrameSyntax::Av2 {
            header,
            sequence,
            multi_frame,
            ..
        } = frame.syntax
        else {
            return Err(MISSING_ASSEMBLY.to_owned());
        };
        let first = ctx
            .session
            .sub_units
            .get(frame.coded.start)
            .ok_or(MISSING_ASSEMBLY)?;
        let first_picture_in_tu = at == 0
            || frames[at - 1].group != frame.group
            || !matches!(frames[at - 1].syntax, FrameSyntax::Av2 { header: previous, .. }
                if previous.xlayer_id() == header.xlayer_id());
        Ok(Self {
            coded: frame.coded.clone(),
            header,
            sequence: parameter(ctx, first.id, sequence)?,
            multi_frame: multi_frame
                .map(|id| parameter(ctx, first.id, id))
                .transpose()?,
            references: index
                .av2_snapshot(first.id)
                .ok_or(MISSING_HISTORY)?
                .restore(),
            first_picture_in_tu,
            replay: None,
        })
    }

    fn frame_context(&self) -> Av2FrameContext<'_> {
        Av2FrameContext {
            header: self.header,
            sequence: &self.sequence,
            multi_frame: self.multi_frame.as_ref(),
            references: Some(&self.references),
            first_picture_in_tu: self.first_picture_in_tu,
        }
    }

    fn context(&mut self, ctx: IndexedUnit<'_>) -> Result<Av2ObuContext<'_>, String> {
        if self.coded.start == ctx.unit.id.0 as usize {
            return Ok(Av2ObuContext::Frame(self.frame_context()));
        }
        if self.replay.is_none() {
            self.replay = Some(Box::new(Replay::new(
                ctx,
                self.coded.start,
                self.frame_context(),
            )?));
        }
        let replay = self.replay.as_mut().expect("initialized above");
        replay.advance(ctx)?;
        Ok(Av2ObuContext::Continuation(replay.group(ctx.unit)))
    }
}

// Only a continuation needs earlier bytes. Keep one cursor for the entire
// record, so every prior group is read at most once, even across IVF records.
struct Replay {
    first: Av2FrameObu<Av2FrameInfo>,
    next: usize,
    remaining: usize,
}

impl Replay {
    fn new(
        ctx: IndexedUnit<'_>,
        start: usize,
        context: Av2FrameContext<'_>,
    ) -> Result<Self, String> {
        let unit = ctx.session.sub_units.get(start).ok_or(MISSING_GROUP)?;
        let raw = source(ctx, unit, Av2TemporalAssembler::MAX_UNIT_BYTES)?;
        let remaining = Av2TemporalAssembler::MAX_UNIT_BYTES - raw.len();
        let mut input = ByteReader::new(raw);
        let first = Av2FrameObu::<Av2FrameInfo>::decode_wire_with(&mut input, context)
            .map_err(|e| e.to_string())?;
        if input.has_remaining() || first.syntax.tile_groups.is_empty() {
            return Err(MISSING_GROUP.to_owned());
        }
        Ok(Self {
            first,
            next: start + 1,
            remaining,
        })
    }

    fn group(&self, unit: &SubUnit) -> Av2ContinuationContext<'_> {
        Av2ContinuationContext {
            first: &self.first.obu,
            info: &self.first.syntax,
            group_index: self.first.syntax.tile_groups.len(),
            offset: unit.byte_range.start,
        }
    }

    fn advance(&mut self, ctx: IndexedUnit<'_>) -> Result<(), String> {
        let end = ctx.unit.id.0 as usize;
        if end < self.next || end - self.next >= Av2TemporalAssembler::MAX_UNIT_OBUS {
            return Err(MISSING_GROUP.to_owned());
        }
        for unit in ctx
            .session
            .sub_units
            .range(self.next..end)
            .filter(|u| frame_bearing(u))
        {
            let raw = source(ctx, unit, self.remaining)?;
            self.remaining -= raw.len();
            let mut input = ByteReader::new(raw);
            let parsed =
                Av2FrameObu::<Av2TileGroup>::decode_wire_with(&mut input, self.group(unit))
                    .map_err(|e| e.to_string())?;
            if input.has_remaining() {
                return Err(MISSING_GROUP.to_owned());
            }
            self.first.syntax.tile_groups.push(parsed.syntax);
        }
        if ctx.unit.byte_range.len() > self.remaining {
            return Err(MISSING_GROUP.to_owned());
        }
        self.next = end;
        Ok(())
    }
}

struct Record<'a> {
    session: &'a AnalysisSession,
    frame: &'a MediaFrame,
    picture: Option<Picture>,
    missing: Option<(Range<usize>, String)>,
}

impl Av2ObuContexts for Record<'_> {
    fn missing_history(&mut self, _index: usize, range: Range<usize>) {
        self.missing
            .get_or_insert_with(|| (range, MISSING_HISTORY.to_owned()));
    }

    fn context(&mut self, index: usize, range: Range<usize>) -> Option<Av2ObuContext<'_>> {
        let Some(unit) = self
            .frame
            .sub_units
            .get(index)
            .and_then(|&id| self.session.sub_unit(id))
        else {
            self.missing
                .get_or_insert_with(|| (range, INVALID_SOURCE.to_owned()));
            return None;
        };
        let start = self.frame.payload_range.start;
        if unit.frame_id != self.frame.id
            || unit.inspect_target != t::AV2_OBU
            || unit.byte_range != (start.checked_add(range.start)?..start.checked_add(range.end)?)
            || !frame_bearing(unit)
        {
            self.missing
                .get_or_insert_with(|| (range, INVALID_SOURCE.to_owned()));
            return None;
        }
        let ctx = IndexedUnit {
            session: self.session,
            frame: self.frame,
            unit,
        };
        if self
            .picture
            .as_ref()
            .is_none_or(|p| !p.coded.contains(&(unit.id.0 as usize)))
        {
            match Picture::load(ctx) {
                Ok(picture) => self.picture = Some(picture),
                Err(reason) => {
                    self.missing.get_or_insert((range, reason));
                    return None;
                }
            }
        }
        match self.picture.as_mut()?.context(ctx) {
            Ok(context) => Some(context),
            Err(reason) => {
                self.missing.get_or_insert((range, reason));
                None
            }
        }
    }
}

pub(crate) fn trace_av2_ivf(session: &AnalysisSession, frame: &MediaFrame, raw: Bytes) -> Trace {
    let mut record = Record {
        session,
        frame,
        picture: None,
        missing: None,
    };
    let result = trace(Av2ObuStream::inspect_bytes_with(raw, &mut record));
    match record.missing {
        Some((range, reason)) => explain(result, reason, range),
        None => result,
    }
}
