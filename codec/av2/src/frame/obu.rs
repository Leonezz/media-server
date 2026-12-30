//! Contextual frame inspection starting at the physical Annex B length.

use std::ops::Range;
use wire_codec::{ByteCursor, StructSchema, WireInspect, WireInspectWith};

use super::{
    Av2ContinuationContext, Av2FrameContext, Av2FrameHeaderPrefix, Av2FrameInfo, Av2TileGroup,
};
use crate::{
    assembly::Av2AssemblyError,
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader},
};

pub(crate) fn same_layer(a: Av2ObuHeader, b: Av2ObuHeader) -> bool {
    a.xlayer_id() == b.xlayer_id()
        && a.mlayer_id() == b.mlayer_id()
        && a.tlayer_id() == b.tlayer_id()
}

/// A physical OBU and the frame or continuation syntax parsed inside it.
/// Inspection coordinates include the original, possibly non-minimal length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av2FrameObu<T> {
    pub obu: Av2Obu,
    pub syntax: T,
}

/// Optional context for each complete OBU in a length-delimited stream.
/// A provider can reuse a single frame's state even in a long record.
pub trait Av2ObuContexts {
    /// The range includes the original length and header in stream coordinates.
    /// Return None for OBUs with no corresponding contextual assembly.
    fn context(&mut self, index: usize, range: Range<usize>) -> Option<Av2ObuContext<'_>>;

    /// The frame header is bounded but depends on unavailable reference history.
    fn missing_history(&mut self, _index: usize, _range: Range<usize>) {}
}

#[derive(Debug, Clone, Copy)]
pub enum Av2ObuContext<'a> {
    Frame(Av2FrameContext<'a>),
    Continuation(Av2ContinuationContext<'a>),
}

impl Av2ObuContext<'_> {
    pub(crate) fn decode_payload<C: ByteCursor>(
        self,
        payload: &mut C,
        header: Av2ObuHeader,
    ) -> Av2CodecResult<(Av2FrameHeaderPrefix, bool)> {
        match self {
            Self::Frame(ctx) => read_frame(payload, header, ctx)
                .map(|(prefix, frame)| (prefix, frame.missing_reference_history())),
            Self::Continuation(ctx) => {
                read_group(payload, header, ctx).map(|(prefix, _)| (prefix, false))
            }
        }
    }
}

fn read_frame<C: ByteCursor>(
    payload: &mut C,
    header: Av2ObuHeader,
    ctx: Av2FrameContext<'_>,
) -> Av2CodecResult<(Av2FrameHeaderPrefix, Av2FrameInfo)> {
    if header != ctx.header {
        return Err(payload.field_error(
            Av2Obu::F.header,
            Av2CodecError::invalid("frame_obu_header", header.obu_type.as_u8()),
        ));
    }
    let info = Av2FrameInfo::decode_wire_with(payload, ctx)?;
    Ok((info.prefix, info))
}

fn read_group<C: ByteCursor>(
    payload: &mut C,
    header: Av2ObuHeader,
    ctx: Av2ContinuationContext<'_>,
) -> Av2CodecResult<(Av2FrameHeaderPrefix, Av2TileGroup)> {
    let first = ctx.first.header();
    let orphan = || Av2CodecError::Assembly {
        offset: ctx.offset,
        problem: Av2AssemblyError::OrphanContinuation,
    };
    if !same_layer(first, header) || header.obu_type != first.obu_type {
        return Err(payload.field_error(Av2Obu::F.header, orphan()));
    }
    let group = Av2TileGroup::decode_wire_with(payload, ctx)?;
    Ok((group.continuation_prefix.ok_or_else(orphan)?, group))
}

impl WireInspectWith<Av2FrameContext<'_>> for Av2FrameObu<Av2FrameInfo> {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = <Av2Obu as WireInspect>::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Av2FrameContext<'_>,
    ) -> Av2CodecResult<Self> {
        let (obu, syntax) =
            Av2Obu::decode_frame_with(c, |payload, header| read_frame(payload, header, ctx))?;
        Ok(Self { obu, syntax })
    }
}

impl WireInspectWith<Av2ContinuationContext<'_>> for Av2FrameObu<Av2TileGroup> {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = <Av2Obu as WireInspect>::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: Av2ContinuationContext<'_>,
    ) -> Av2CodecResult<Self> {
        let (obu, syntax) =
            Av2Obu::decode_frame_with(c, |payload, header| read_group(payload, header, ctx))?;
        Ok(Self { obu, syntax })
    }
}
