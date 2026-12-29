//! MPEG-4 Visual (Part 2) inspection and optional picture reconstruction.
//! A container supplies the exact configuration or sample boundary. The
//! input context is a value and never commits a partial layer on error.
pub mod access;
pub mod block;
mod clock;
pub mod codes;
#[cfg(feature = "decode")]
pub mod decode;
mod layer;
mod object;
pub mod picture;
mod plane;
mod quant;
mod timing;

pub use codes::{CodingType, DcThreshold, ProfileLevel, StartCode};
pub use layer::{
    BufferModel, Control, Layer, LayerIdentifier, NewPrediction, PixelAspect, Rectangle,
    Resilience, Tools, VideoLayer,
};
pub use object::{ColourDescription, ObjectIdentifier, VideoSignal, VisualObject};
pub use plane::{CodedPlane, Interlace, Plane, Prediction};
pub use quant::{Matrices, Matrix, Precision};
pub use timing::{Group, Resolution, Timing};

use crate::{VideoError, VideoResult, error::invalid, start};
use bytes::Buf;
use std::ops::Range;
use wire_codec::{
    BitCursor, BitRead, ByteCursor, ByteReader, FieldSpec, StructSchema, WireDecodeWith,
    WireInspectWith, WireSchema,
};

fn marker(b: &mut impl BitCursor, field: FieldSpec) -> VideoResult<()> {
    start::literal(b, field, 1, 1, "marker_bit")
}

fn align(b: &mut impl BitCursor) -> VideoResult<()> {
    // next_start_code() and next_resync_marker() contribute a zero and
    // then ones to the next byte boundary (ISO/IEC 14496-2, 5.2.4–5).
    start::literal(b, Unit::F.zero_bit, 1, 0, "zero_bit")?;
    while !b.is_byte_aligned() {
        start::literal(b, Unit::F.one_bit, 1, 1, "one_bit")?;
    }
    Ok(())
}

fn stuffing(b: &mut impl BitCursor) -> VideoResult<()> {
    align(b)?;
    if b.has_bits(1) {
        return Err(invalid(
            "stuffing_bytes",
            b.available_bits_up_to(u32::MAX as usize) as u64 / 8,
        ));
    }
    Ok(())
}

fn remaining_bits(
    b: &mut impl BitCursor,
    field: FieldSpec,
    end: usize,
    name: &'static str,
) -> VideoResult<Range<usize>> {
    let range = remaining_range(b, end);
    if range.is_empty() {
        return Err(VideoError::Missing { syntax: name });
    }
    b.bit_range(field, range.len() as u32)?;
    Ok(range)
}

fn remaining_range(b: &impl BitRead, end: usize) -> Range<usize> {
    // 'end' is relative to the caller's bounded (at most 64 MiB) sample.
    end - b.available_bits_up_to(end)..end
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredReason {
    MissingLayer,
    UnknownLayer,
    Studio,
    NonRectangular,
    Sprite,
    ComplexityEstimation,
    Scalability,
}

impl DeferredReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingLayer => "missing layer",
            Self::UnknownLayer => "unknown layer",
            Self::Studio => "studio profile",
            Self::NonRectangular => "non-rectangular shape",
            Self::Sprite => "sprite coding",
            Self::ComplexityEstimation => "complexity estimation",
            Self::Scalability => "scalability",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2",semantics="6.3")]
#[wire_opaque(
    unparsed_bits,
    doc = "Exact suffix requiring another syntax or additional context."
)]
pub struct Deferred {
    #[wire(skip)]
    pub reason: DeferredReason,
    #[wire(skip)]
    pub unparsed_bits: Range<usize>,
}

impl Deferred {
    fn read(b: &mut impl BitCursor, end: usize, reason: DeferredReason) -> VideoResult<Self> {
        Ok(Self {
            reason,
            unparsed_bits: remaining_bits(b, Self::F.unparsed_bits, end, "visual header")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section<T> {
    Parsed(T),
    Deferred(Deferred),
}
impl<T> Section<T> {
    pub fn available(&self) -> Result<&T, DeferredReason> {
        match self {
            Self::Parsed(v) => Ok(v),
            Self::Deferred(v) => Err(v.reason),
        }
    }
    fn defer(b: &mut impl BitCursor, end: usize, reason: DeferredReason) -> VideoResult<Self> {
        Deferred::read(b, end, reason).map(Self::Deferred)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.2",semantics="6.3.2")]
pub struct Sequence {
    /// Signalled profile and level of this visual sequence.
    #[wire(values=ProfileLevel)]
    pub profile_and_level_indication: ProfileLevel,
}

// A new layer inherits this object even after a non-replayable sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Object {
    profile: Option<ProfileLevel>,
    visual: Option<VisualObject>,
    id: Option<codes::ObjectId>,
}

/// A small, immutable projection of the preceding headers for boundary-aware
/// VOP parsing. This value never owns reference pictures or decoder state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    object: Object,
    layout: Result<plane::Layout, DeferredReason>,
}
impl Default for Context {
    fn default() -> Self {
        Self {
            object: Object::default(),
            layout: Err(DeferredReason::MissingLayer),
        }
    }
}
impl Context {
    pub fn profile(self) -> Option<ProfileLevel> {
        self.object.profile
    }
    pub fn resolution(self) -> Result<Resolution, DeferredReason> {
        self.layout.map(|l| l.resolution)
    }
    fn object_version(self) -> codes::Version {
        self.object
            .visual
            .and_then(|o| o.identifier)
            .map_or(codes::Version::One, |id| id.visual_object_verid)
    }
    fn studio_sequence(self) -> bool {
        self.profile().is_some_and(ProfileLevel::studio)
    }
    fn reset_layer(&mut self) {
        self.layout = Err(
            if self.studio_sequence() || self.object_version() == codes::Version::Studio {
                DeferredReason::Studio
            } else {
                DeferredReason::MissingLayer
            },
        );
    }
    fn apply(&mut self, unit: &Unit) {
        match &unit.header {
            Header::Sequence(sequence) => {
                self.object = Object {
                    profile: Some(sequence.profile_and_level_indication),
                    ..Object::default()
                };
                self.reset_layer();
            }
            Header::SequenceEnd | Header::SessionError => *self = Self::default(),
            Header::VisualObject(object) => {
                self.object.visual = object.available().ok().copied();
                self.object.id = None;
                self.reset_layer();
            }
            Header::VideoObject => {
                if let StartCode::VideoObject(id) = unit.start_code {
                    self.object.id = Some(id);
                }
                self.reset_layer();
            }
            Header::Layer(layer) => self.layout = layer.layout(),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Header {
    Sequence(Sequence),
    SequenceEnd,
    SessionError,
    VisualObject(Section<VisualObject>),
    VideoObject,
    Layer(Layer),
    Group(Section<Group>),
    Plane(Section<Plane>),
    UserData(Range<usize>),
    /// Reserved codes and separately specified syntax classes. Their
    /// individual code and exact byte range remain available.
    Other(Range<usize>),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_unit",spec=media_standards::ISO_14496_2_2004,syntax="6.2.1",semantics="6.3")]
#[wire_transient(start_code_prefix, doc = "Fixed three-octet prefix 00 00 01.")]
#[wire_transient(
    zero_bit,
    doc = "Start of alignment before a start code or resynchronisation marker."
)]
#[wire_transient(one_bit, doc = "Fill bit completing byte alignment.")]
#[wire_scope(visual_object_sequence, doc = "Profile and level information.")]
#[wire_scope(
    visual_object,
    doc = "Visual object identifier and signal description."
)]
#[wire_scope(video_object_layer, doc = "Layer timing and coding tools.")]
#[wire_scope(group_of_vop, doc = "Time of the first plane in this group.")]
#[wire_scope(
    video_object_plane,
    doc = "Prediction mode, time and coded-plane parameters."
)]
#[wire_opaque(user_data, doc = "Application-defined user data.")]
#[wire_opaque(other, doc = "Additional visual syntax identified by the start code.")]
pub struct Unit {
    /// Visual start code following the prefix.
    #[wire(values=StartCode)]
    pub start_code: StartCode,
    #[wire(skip)]
    pub range: Range<usize>,
    #[wire(skip)]
    pub header: Header,
}

impl Unit {
    fn read(c: &mut impl ByteCursor, offset: usize, context: Context) -> VideoResult<Self> {
        let f = Self::F;
        start::prefix(c, f.start_code_prefix)?;
        let code = c.try_map_u8(f.start_code, StartCode::try_from)?;
        let size = start::payload_bytes(c)?;
        let body = offset + start::HEADER_BYTES;
        let end = body + size;
        let bit_end = end * 8;
        let header = match code {
            StartCode::Sequence => {
                Header::Sequence(c.msb_bits(f.visual_object_sequence, size, |b| {
                    let profile_and_level_indication = b.try_map_bits(
                        Sequence::F.profile_and_level_indication,
                        ProfileLevel::BITS,
                        |v| ProfileLevel::try_from(v as u8),
                    )?;
                    if b.has_bits(1) {
                        return Err(invalid("sequence_header_bytes", size as u64));
                    }
                    Ok(Sequence {
                        profile_and_level_indication,
                    })
                })?)
            }
            StartCode::VisualObject => {
                Header::VisualObject(c.msb_bits(f.visual_object, size, |b| {
                    if context.studio_sequence() {
                        return Section::defer(b, bit_end, DeferredReason::Studio);
                    }
                    let value = VisualObject::read(b)?;
                    stuffing(b)?;
                    Ok(Section::Parsed(value))
                })?)
            }
            StartCode::Layer(_) => Header::Layer(c.msb_bits(f.video_object_layer, size, |b| {
                Layer::read(b, context, bit_end)
            })?),
            StartCode::Group => Header::Group(c.msb_bits(f.group_of_vop, size, |b| {
                if matches!(context.layout, Err(DeferredReason::Studio)) {
                    return Section::defer(b, bit_end, DeferredReason::Studio);
                }
                let value = Group::read(b)?;
                stuffing(b)?;
                Ok(Section::Parsed(value))
            })?),
            StartCode::Plane => {
                Header::Plane(
                    c.msb_bits(f.video_object_plane, size, |b| match context.layout {
                        Ok(layout) => Plane::read(b, layout, bit_end).map(Section::Parsed),
                        Err(reason) => Section::defer(b, bit_end, reason),
                    })?,
                )
            }
            StartCode::VideoObject(_) => Header::VideoObject,
            StartCode::SequenceEnd => Header::SequenceEnd,
            StartCode::SessionError => Header::SessionError,
            StartCode::UserData => {
                if size != 0 {
                    c.advance(f.user_data, size)?;
                }
                Header::UserData(body..end)
            }
            _ => {
                if size != 0 {
                    c.advance(f.other, size)?;
                }
                Header::Other(body..end)
            }
        };
        if size != 0
            && matches!(
                header,
                Header::VideoObject | Header::SequenceEnd | Header::SessionError
            )
        {
            return Err(c.field_error(
                f.start_code,
                invalid("unexpected_payload_bytes", size as u64),
            ));
        }
        Ok(Self {
            start_code: code,
            range: offset..end,
            header,
        })
    }
}

/// One bounded description or sample. An incomplete parse never yields
/// a context that can change the meaning of a later sample.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_headers",spec=media_standards::ISO_14496_2_2004,syntax="6.2",semantics="6.3")]
#[wire_scope(bitstream, doc = "The complete bounded record in transmission order.")]
#[wire_transient(leading_zero, doc = "Zero octets before the first prefix.")]
#[wire_scope(unit, doc = "A start code and the complete span it owns.")]
pub struct Headers {
    #[wire(skip)]
    units: Vec<Unit>,
    // A sample plan must not reinterpret a VOP read with another VOL.
    #[wire(skip)]
    initial: Context,
    #[wire(skip)]
    context: Context,
}
impl Headers {
    pub fn units(&self) -> &[Unit] {
        &self.units
    }
    pub fn context(&self) -> Context {
        self.context
    }
}
impl WireDecodeWith<Context> for Headers {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(reader: &mut ByteReader<B>, ctx: Context) -> VideoResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}
impl WireInspectWith<Context> for Headers {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, mut ctx: Context) -> VideoResult<Self> {
        c.scope(Self::F.bitstream, |c| {
            let initial = ctx;
            let units = start::units(c, Self::F.leading_zero, Self::F.unit, |c, offset, _| {
                let unit = Unit::read(c, offset, ctx)?;
                ctx.apply(&unit);
                Ok(unit)
            })?;
            Ok(Self {
                units,
                initial,
                context: ctx,
            })
        })
    }
}
