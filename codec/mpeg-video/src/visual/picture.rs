//! Detailed, opt-in reading of a single MPEG-4 Visual VOP. The enclosing
//! sample or configuration supplies the active VOL. Header-only consumers
//! use the same VOP syntax without retaining any macroblocks.
mod bidirectional;
mod macroblock;
mod motion;
mod packet;
mod page;

use super::{
    CodedPlane, CodingType, Layer, Plane, StartCode,
    codes::ChromaFormat,
    layer::{DIMENSION_BITS, QUANT_BITS, Rectangular},
    plane,
};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
    raster::{FrameLayout, RowAlignment, Sampling},
    start,
};
use bytes::Buf;
use std::fmt;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

pub use crate::motion::MotionCode;
pub use bidirectional::{
    BMotion, BackwardReferences, Bidirectional, Dbquant, Directions, FieldVectors,
};
use macroblock::Mode;
pub use macroblock::{Dquant, Macroblock, MacroblockType};
pub use motion::{FieldReferences, ForwardMotion, MotionVector};
pub use packet::{HeaderExtension, PacketHeader, VideoPacket};
pub use page::{PictureContext, inspect};

const MAX_DIMENSION: u16 = (1 << DIMENSION_BITS) - 1;
pub(super) const SAMPLE_BITS: u8 = 8;
const LUMA: usize = 4;
pub(super) const BLOCKS: usize = LUMA + 2;

/// Checked syntax of a non-scalable, rectangular, combined (non-partitioned)
/// layer. No decoder state or reference images are retained here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Combined {
    layout: plane::Layout,
    size: (u16, u16),
    resync: bool,
}

impl TryFrom<&Layer> for Combined {
    type Error = VideoError;
    fn try_from(layer: &Layer) -> VideoResult<Self> {
        Self::prepare(layer).map(|(layout, _)| layout)
    }
}

impl Combined {
    pub(super) fn prepare(layer: &Layer) -> VideoResult<(Self, Rectangular<'_>)> {
        let rect = layer
            .rectangular()
            .map_err(|reason| VideoError::DeferredLayer { reason })?;
        if let Some(control) = rect.layer.control
            && let ChromaFormat::Reserved(value) = control.chroma_format
        {
            return Err(unsupported("chroma_format", value));
        }
        if let Some(p) = rect.tools.precision {
            if p.bits_per_pixel.get() != SAMPLE_BITS {
                return Err(unsupported("bits_per_pixel", p.bits_per_pixel.get()));
            }
            if p.quant_precision.get() != QUANT_BITS {
                return Err(unsupported("quant_precision", p.quant_precision.get()));
            }
        }
        if rect.resilience.reversible_vlc.is_some() {
            return Err(unsupported("data_partitioned", 1u8));
        }
        let layout = rect.layout();
        if layout.new_prediction {
            return Err(unsupported("newpred_enable", 1u8));
        }
        if layout.reduced_resolution {
            return Err(unsupported("reduced_resolution_vop_enable", 1u8));
        }
        let width = rect.rectangle.video_object_layer_width.get();
        let height = rect.rectangle.video_object_layer_height.get();
        if width > MAX_DIMENSION {
            return Err(invalid("video_object_layer_width", width));
        }
        if height > MAX_DIMENSION {
            return Err(invalid("video_object_layer_height", height));
        }
        Ok((
            Self {
                layout,
                size: (width, height),
                resync: !rect.resilience.resync_marker_disable,
            },
            rect,
        ))
    }

    // Framing and decoding enforce the same storage budget. Raw
    // macroblock inspection only needs the syntax-level dimensions.
    pub(super) fn frame_layout(self) -> VideoResult<FrameLayout> {
        FrameLayout::try_new(
            self.dimensions(),
            RowAlignment::Macroblock,
            Sampling::Yuv420,
        )
    }

    pub(super) fn resolution(self) -> super::Resolution {
        self.layout.resolution
    }

    pub fn dimensions(self) -> (u16, u16) {
        self.size
    }

    pub fn columns(self) -> u16 {
        RowAlignment::Macroblock.macroblocks(self.size).0
    }
    pub fn rows(self) -> u16 {
        RowAlignment::Macroblock.macroblocks(self.size).1
    }

    fn count(self) -> u32 {
        u32::from(self.columns()) * u32::from(self.rows())
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_picture",spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_transient(start_code_prefix, doc = "Byte-aligned 00 00 01 prefix.")]
#[wire_transient(vop_start_code, doc = "Fixed VOP code following the prefix.")]
#[wire_scope(
    video_object_plane,
    doc = "Plane header and the coded video packets, if present."
)]
#[wire_scope(
    video_packet,
    doc = "Consecutive macroblocks with one initial quantiser."
)]
pub struct Picture {
    #[wire(skip)]
    layer: Combined,
    #[wire(skip)]
    header: Plane,
    #[wire(skip)]
    packets: Vec<VideoPacket>,
}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("header", &self.header)
            .field("packets", &self.packets.len())
            .finish()
    }
}

impl Picture {
    pub fn header(&self) -> &Plane {
        &self.header
    }

    /// Empty on an uncoded VOP. The first packet inherits the VOP header.
    pub fn packets(&self) -> &[VideoPacket] {
        &self.packets
    }
}

impl WireDecodeWith<Combined> for Picture {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(reader: &mut ByteReader<B>, ctx: Combined) -> VideoResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<Combined> for Picture {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: Combined) -> VideoResult<Self> {
        Self::collect(c, ctx, None)
    }
}

/// The future reference in display order has already arrived in decoding
/// order. Only its active layout and P-VOP skip flags affect B-VOP syntax.
/// Rebuild after a new coded I/P-VOP. Discard at a VOL change or seek.
pub struct FutureReference {
    layer: Combined,
    flags: ReferenceFlags,
}

enum ReferenceFlags {
    Intra,
    Predictive(Box<[bool]>),
}

impl FutureReference {
    fn from_flags(
        layer: Combined,
        header: &Plane,
        flags: impl IntoIterator<Item = bool>,
    ) -> VideoResult<Self> {
        if header.coded.is_none() {
            return Err(invalid("vop_coded", 0u8));
        }
        let flags = match header.vop_coding_type {
            CodingType::Intra => ReferenceFlags::Intra,
            CodingType::Predictive => ReferenceFlags::Predictive(flags.into_iter().collect()),
            kind => return Err(invalid("reference_vop_coding_type", u8::from(kind))),
        };
        Ok(Self { layer, flags })
    }

    fn skipped(&self, index: u32) -> VideoResult<bool> {
        match &self.flags {
            ReferenceFlags::Intra => Ok(false),
            ReferenceFlags::Predictive(skip) => skip
                .get(index as usize)
                .copied()
                .ok_or_else(|| invalid("macroblock_number", index)),
        }
    }
}

impl fmt::Debug for FutureReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FutureReference")
            .field("layer", &self.layer)
            .finish()
    }
}

impl TryFrom<&Picture> for FutureReference {
    type Error = VideoError;
    fn try_from(picture: &Picture) -> VideoResult<Self> {
        Self::from_flags(
            picture.layer,
            &picture.header,
            picture
                .packets
                .iter()
                .flat_map(VideoPacket::macroblocks)
                .map(|mb| mb.kind() == MacroblockType::Skipped),
        )
    }
}

impl WireDecodeWith<&FutureReference> for Picture {
    type Error = VideoError;
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: &FutureReference,
    ) -> VideoResult<Self> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspectWith<&FutureReference> for Picture {
    type Error = VideoError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: &FutureReference) -> VideoResult<Self> {
        Self::collect(c, ctx.layer, Some(ctx))
    }
}

/// Complete syntax, bounded inspection pages and reconstruction all
/// consume the same macroblock stream. Only a full Picture retains it.
pub(super) trait Texture {
    fn window(&mut self) -> Option<&mut packet::Window> {
        None
    }
    fn begin(&mut self, _prefix: plane::Prefix, _coded: &CodedPlane) -> VideoResult<()> {
        Ok(())
    }
    fn co_located_not_coded(&self, _index: u32) -> VideoResult<bool> {
        Err(VideoError::Missing {
            syntax: "co_located_not_coded",
        })
    }
    fn macroblock(
        &mut self,
        coded: &CodedPlane,
        packet_start: u32,
        index: u32,
        mb: Macroblock,
    ) -> VideoResult<()>;
    fn end_packet(&mut self, _header: Option<PacketHeader>) {}
}

impl Picture {
    fn collect(
        c: &mut impl ByteCursor,
        layer: Combined,
        future: Option<&FutureReference>,
    ) -> VideoResult<Self> {
        let mut collect = packet::Collector::new(future);
        let header = Self::read_into(c, layer, &mut collect)?;
        Ok(Self {
            layer,
            header,
            packets: collect.packets,
        })
    }

    pub(super) fn read_into(
        c: &mut impl ByteCursor,
        ctx: Combined,
        texture: &mut impl Texture,
    ) -> VideoResult<Plane> {
        let f = Self::F;
        start::prefix(c, f.start_code_prefix)?;
        c.try_map_u8(f.vop_start_code, |value| {
            if StartCode::try_from(value)? != StartCode::Plane {
                return Err(invalid("vop_start_code", value));
            }
            Ok::<_, VideoError>(())
        })?;
        let size = start::payload_bytes(c)?;
        let end = (start::HEADER_BYTES + size) * 8;
        c.msb_bits(f.video_object_plane, size, |b| {
            Plane::read_with(b, ctx.layout, end, |b, prefix, coded| {
                texture.begin(prefix, coded)?;
                packet::read(b, ctx, prefix, coded, texture)
            })
        })
    }
}
