//! Detailed, opt-in reading of a single MPEG-4 Visual VOP. The enclosing
//! sample or configuration supplies the active VOL. Header-only consumers
//! use the same VOP syntax without retaining any macroblocks.
mod macroblock;
mod motion;
mod packet;

use super::{
    CodedPlane, CodingType, Layer, Plane, StartCode,
    codes::ChromaFormat,
    layer::{DIMENSION_BITS, QUANT_BITS, Rectangular},
    plane,
};
use crate::{
    VideoError, VideoResult,
    error::{invalid, unsupported},
    raster::RowAlignment,
    start,
};
use bytes::Buf;
use std::fmt;
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith, WireSchema,
};

pub use crate::motion::MotionCode;
pub use macroblock::{Dquant, Macroblock, MacroblockType};
pub use motion::{FieldReferences, ForwardMotion, MotionVector};
pub use packet::{HeaderExtension, PacketHeader, VideoPacket};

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
        let mut collect = packet::Collector::default();
        let header = Self::read_into(c, ctx, &mut collect)?;
        Ok(Self {
            header,
            packets: collect.packets,
        })
    }
}

/// A syntax inspection retains all packets. A pixel decoder consumes each
/// macroblock immediately and commits only a complete, exact VOP.
pub(super) trait Texture {
    fn begin(&mut self, _kind: CodingType, _coded: &CodedPlane) -> VideoResult<()> {
        Ok(())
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
                if prefix.coding == CodingType::Bidirectional {
                    return Err(unsupported("vop_coding_type", u8::from(prefix.coding)));
                }
                texture.begin(prefix.coding, coded)?;
                packet::read(b, ctx, prefix, coded, texture)
            })
        })
    }
}
