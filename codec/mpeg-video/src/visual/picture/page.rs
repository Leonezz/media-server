//! A byte may cross macroblocks or sit beside a long run of zero-bit B
//! decisions. Validate one whole VOP without retaining its texture, then
//! trace the selected groups and the first failure in physical bit order.
use super::{
    CodedPlane, CodingType, Combined, FutureReference, Macroblock, MacroblockType, Picture, Plane,
    Texture, VideoError, VideoResult, invalid, packet::Window, plane,
};
use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, InspectReport, StructSchema, SyntaxTree, WireDecodeWith,
    WireInspectWith,
};

/// B syntax needs only the next I/P picture in presentation order.
/// Its layer is authoritative for the co-located skip map.
#[derive(Debug, Clone, Copy)]
pub enum PictureContext<'a> {
    Layer(Combined),
    Future(&'a FutureReference),
}

impl PictureContext<'_> {
    fn layer(self) -> Combined {
        match self {
            Self::Layer(layer) => layer,
            Self::Future(reference) => reference.layer,
        }
    }
}

/// Inspect one exact VOP, starting at its four-byte start code. Select the
/// macroblocks containing bits of a VOP-relative byte, or the first one by
/// default. A selected header or alignment byte need not own a macroblock.
/// The returned header has the same ranges as a fully collected Picture.
pub fn inspect(
    raw: Bytes,
    context: PictureContext<'_>,
    focus: Option<usize>,
    cancelled: &mut dyn FnMut() -> bool,
) -> InspectReport<Plane, VideoError> {
    let fail = |error| InspectReport {
        parsed: Err(error),
        tree: SyntaxTree::default(),
    };
    if cancelled() {
        return fail(VideoError::Cancelled);
    }
    if let Some(at) = focus
        && at >= raw.len()
    {
        return fail(invalid("focus_byte", at as u64));
    }
    let mut view = View {
        context,
        window: Window::new(focus),
        cancelled,
    };
    // Even a failed prefix contributes every earlier complete run. The
    // failing field itself is read again with tracing, as is the exact tail.
    let measured = Picture::read_into(
        &mut ByteReader::from_slice(&raw),
        context.layer(),
        &mut view,
    );
    if matches!(measured, Err(VideoError::Cancelled)) || (view.cancelled)() {
        return fail(VideoError::Cancelled);
    }
    view.window.expand();
    let InspectReport { parsed, tree } = Projected::inspect_bytes_with(raw, view);
    if matches!(parsed, Err(VideoError::Cancelled)) {
        // The trace marks an interrupted scope invalid. Cancellation
        // says nothing about the input and must not publish that tree.
        return fail(VideoError::Cancelled);
    }
    InspectReport {
        parsed: parsed.and_then(|p| measured.map(|_| p.0)),
        tree,
    }
}

struct Projected(Plane);

struct View<'a> {
    context: PictureContext<'a>,
    window: Window,
    cancelled: &'a mut dyn FnMut() -> bool,
}

impl WireInspectWith<View<'_>> for Projected {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Picture::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, mut view: View<'_>) -> VideoResult<Self> {
        let header = Picture::read_into(c, view.context.layer(), &mut view)?;
        if (view.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        Ok(Self(header))
    }
}

impl Texture for View<'_> {
    fn window(&mut self) -> Option<&mut Window> {
        Some(&mut self.window)
    }
    fn co_located_not_coded(&self, index: u32) -> VideoResult<bool> {
        match self.context {
            PictureContext::Future(reference) => reference.skipped(index),
            PictureContext::Layer(_) => Err(VideoError::Missing {
                syntax: "co_located_not_coded",
            }),
        }
    }
    fn macroblock(&mut self, _: &CodedPlane, _: u32, _: u32, _: Macroblock) -> VideoResult<()> {
        if (self.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        Ok(())
    }
}

struct Scan<'a> {
    layer: Combined,
    skipped: Vec<bool>,
    cancelled: &'a mut dyn FnMut() -> bool,
}

impl FutureReference {
    /// Validate an entire I/P VOP, including its final alignment. Retain
    /// only the layer and P skip flags needed to parse subsequent B-VOPs.
    pub fn scan(
        raw: Bytes,
        layer: Combined,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> VideoResult<Self> {
        Self::decode_with_exact(
            raw,
            Scan {
                layer,
                skipped: Vec::new(),
                cancelled,
            },
        )
    }
}

impl WireDecodeWith<Scan<'_>> for FutureReference {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        mut scan: Scan<'_>,
    ) -> VideoResult<Self> {
        if (scan.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        let plane = Picture::read_into(reader, scan.layer, &mut scan)?;
        if (scan.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        Self::from_flags(scan.layer, &plane, scan.skipped)
    }
}

impl Texture for Scan<'_> {
    fn begin(&mut self, prefix: plane::Prefix, _: &CodedPlane) -> VideoResult<()> {
        match prefix.coding {
            CodingType::Intra | CodingType::Predictive => Ok(()),
            kind => Err(invalid("reference_vop_coding_type", u8::from(kind))),
        }
    }
    fn macroblock(
        &mut self,
        coded: &CodedPlane,
        _: u32,
        _: u32,
        mb: Macroblock,
    ) -> VideoResult<()> {
        if (self.cancelled)() {
            return Err(VideoError::Cancelled);
        }
        if coded.vop_fcode_forward.is_some() {
            if self.skipped.is_empty() {
                self.skipped.reserve_exact(self.layer.count() as usize);
            }
            self.skipped.push(mb.kind() == MacroblockType::Skipped);
        }
        Ok(())
    }
}
