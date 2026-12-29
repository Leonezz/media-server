//! A resynchronisation marker starts a fresh packet. It never licenses
//! skipping, overwriting or synthesising missing macroblocks.
use super::{Combined, Macroblock, Picture, QUANT_BITS, Texture};
use crate::{
    VideoError, VideoResult,
    error::invalid,
    start,
    visual::{
        CodedPlane, CodingType, DcThreshold, align, marker,
        plane::{self, Prefix},
        stuffing,
    },
};
use std::{fmt, num::NonZeroU8};
use wire_codec::{BitCursor, MsbLookahead, WireSchema};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

const RESYNC_PREFIX_BITS: u32 = 16;
// Tables B.6–7. In a P-VOP the stuffing word starts with not_coded=0.
// Once a zero prefix rules out every real MCBPC, report a cut-off
// stuffing word as truncated even if its terminating one is missing.
const INTRA_STUFFING: (u32, u32) = (9, 6);
const PREDICTIVE_STUFFING: (u32, u32) = (10, 9);
// Independent work and retention bounds, in addition to the 13-bit
// dimensions and start-code byte budget. No allocation from a VOL count.
const MAX_STUFFING: usize = 65_536;
const MAX_COEFFICIENTS: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_packet_extension",spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_transient(marker_bit, doc = "One bit separating repeated timing fields.")]
pub struct HeaderExtension {
    /// Repeated whole-second part of the VOP clock.
    pub modulo_time_base: u16,
    /// Repeated fractional part of the VOP clock.
    pub vop_time_increment: u16,
    /// Prediction type repeated for resynchronisation.
    #[wire(values=CodingType)]
    pub vop_coding_type: CodingType,
    /// Repeated intra DC switch.
    #[wire(values=DcThreshold)]
    pub intra_dc_vlc_thr: DcThreshold,
    /// Repeated forward motion range for predictive VOPs.
    pub vop_fcode_forward: Option<NonZeroU8>,
}

#[derive(Clone, Copy)]
struct PacketContext {
    layer: Combined,
    prefix: Prefix,
    threshold: DcThreshold,
    forward: Option<NonZeroU8>,
}

impl PacketContext {
    fn marker_bits(self) -> u32 {
        RESYNC_PREFIX_BITS + self.forward.map_or(1, |v| u32::from(v.get()))
    }
    fn stuffing(self) -> (u32, u32) {
        if self.forward.is_some() {
            PREDICTIVE_STUFFING
        } else {
            INTRA_STUFFING
        }
    }
}

impl HeaderExtension {
    fn read(b: &mut impl BitCursor, ctx: PacketContext) -> VideoResult<Self> {
        let f = Self::F;
        let modulo_time_base = plane::seconds(b, f.modulo_time_base)?;
        if modulo_time_base != ctx.prefix.seconds {
            return Err(b.field_error(
                f.modulo_time_base,
                invalid("modulo_time_base", modulo_time_base),
            ));
        }
        marker(b, f.marker_bit)?;
        let vop_time_increment =
            ctx.layer
                .layout
                .resolution
                .increment(b, f.vop_time_increment, "vop_time_increment")?;
        if vop_time_increment != ctx.prefix.increment {
            return Err(b.field_error(
                f.vop_time_increment,
                invalid("vop_time_increment", vop_time_increment),
            ));
        }
        marker(b, f.marker_bit)?;
        let vop_coding_type = b.try_map_bits(f.vop_coding_type, 2, |v| {
            let value = CodingType::try_from(v as u8)?;
            if value != ctx.prefix.coding {
                return Err(invalid("vop_coding_type", v));
            }
            Ok(value)
        })?;
        let intra_dc_vlc_thr = b.try_map_bits(f.intra_dc_vlc_thr, DcThreshold::BITS, |v| {
            let value = DcThreshold::try_from(v as u8)?;
            if value != ctx.threshold {
                return Err(invalid("intra_dc_vlc_thr", v));
            }
            Ok(value)
        })?;
        let vop_fcode_forward = if let Some(expected) = ctx.forward {
            let value = plane::fcode(b, f.vop_fcode_forward, "vop_fcode_forward")?;
            if value != expected {
                return Err(b.field_error(
                    f.vop_fcode_forward,
                    invalid("vop_fcode_forward", value.get()),
                ));
            }
            Some(value)
        } else {
            None
        };
        Ok(Self {
            modulo_time_base,
            vop_time_increment,
            vop_coding_type,
            intra_dc_vlc_thr,
            vop_fcode_forward,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_packet_header",spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_transient(
    resync_marker,
    binary,
    doc = "Byte-aligned sequence of zeroes and a final one."
)]
#[wire_transient(header_extension_code, doc = "A copy of the VOP fields follows.")]
pub struct PacketHeader {
    /// Zero-based address of the first macroblock in this packet.
    pub macroblock_number: u32,
    /// Absolute initial quantiser for this packet.
    pub quant_scale: NonZeroU8,
    /// Optional resynchronisation copy of plane fields.
    pub extension: Option<HeaderExtension>,
}

impl PacketHeader {
    fn read(b: &mut impl BitCursor, ctx: PacketContext, next: u32) -> VideoResult<Self> {
        let f = Self::F;
        start::literal(b, f.resync_marker, ctx.marker_bits(), 1, "resync_marker")?;
        let width = (u32::BITS - (ctx.layer.count() - 1).leading_zeros()).max(1);
        let macroblock_number = b.try_map_bits(f.macroblock_number, width, |v| {
            if v != u64::from(next) {
                return Err(invalid("macroblock_number", v));
            }
            Ok(next)
        })?;
        let quant_scale = b.try_map_bits(f.quant_scale, QUANT_BITS.into(), |v| {
            NonZeroU8::new(v as u8).ok_or_else(|| invalid("quant_scale", v))
        })?;
        let extension = if b.bit(f.header_extension_code)? {
            Some(b.scope(f.extension, |b| HeaderExtension::read(b, ctx))?)
        } else {
            None
        };
        Ok(Self {
            macroblock_number,
            quant_scale,
            extension,
        })
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_video_packet",spec=media_standards::ISO_14496_2_2004,syntax="6.2.5",semantics="6.3.5")]
#[wire_scope(
    macroblock,
    doc = "One macroblock indexed by its absolute position in the VOP."
)]
#[wire_transient(
    macroblock_stuffing,
    binary,
    doc = "Fixed stuffing code, with no macroblock address."
)]
pub struct VideoPacket {
    /// Present after a resynchronisation marker. The first packet uses the VOP header.
    header: Option<PacketHeader>,
    #[wire(skip)]
    macroblocks: Box<[Macroblock]>,
}

impl fmt::Debug for VideoPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoPacket")
            .field("header", &self.header)
            .field("macroblocks", &self.macroblocks.len())
            .finish()
    }
}

impl VideoPacket {
    pub fn header(&self) -> Option<&PacketHeader> {
        self.header.as_ref()
    }
    pub fn macroblocks(&self) -> &[Macroblock] {
        &self.macroblocks
    }
}

#[derive(Default)]
pub(super) struct Collector {
    pub(super) packets: Vec<VideoPacket>,
    current: Vec<Macroblock>,
}

impl Texture for Collector {
    fn macroblock(&mut self, _: &CodedPlane, _: u32, _: u32, mb: Macroblock) -> VideoResult<()> {
        self.current.push(mb);
        Ok(())
    }

    fn end_packet(&mut self, header: Option<PacketHeader>) {
        self.packets.push(VideoPacket {
            header,
            macroblocks: std::mem::take(&mut self.current).into_boxed_slice(),
        });
    }
}

#[derive(Default)]
struct Progress {
    next: u32,
    stuffing: usize,
    coefficients: usize,
}

impl Progress {
    fn skip_stuffing(&mut self, b: &mut impl MsbLookahead, ctx: PacketContext) -> VideoResult<()> {
        let (bits, _) = ctx.stuffing();
        while b.has_bits(bits as usize) && b.peek_bits(bits)? == 1 {
            if self.stuffing == MAX_STUFFING {
                return Err(VideoError::Limit {
                    resource: "macroblock stuffing codes",
                    limit: MAX_STUFFING,
                });
            }
            Self::stuffing_word(b, bits)?;
            self.stuffing += 1;
        }
        Ok(())
    }

    fn stuffing_word(b: &mut impl BitCursor, bits: u32) -> VideoResult<()> {
        start::literal(
            b,
            VideoPacket::F.macroblock_stuffing,
            bits,
            1,
            "macroblock_stuffing",
        )
    }

    // A single alignment zero and a zero byte also look like the first
    // nine bits of P stuffing. Only classify a partial word once we know
    // another macroblock must follow in this same packet.
    fn check_prefix(b: &mut impl MsbLookahead, ctx: PacketContext) -> VideoResult<()> {
        let (bits, min_prefix) = ctx.stuffing();
        if !b.has_bits(bits as usize) {
            let width = b.available_bits_up_to(bits as usize) as u32;
            if width >= min_prefix && b.peek_bits(width)? == 0 {
                Self::stuffing_word(b, bits)?;
            }
        }
        Ok(())
    }

    fn read_packet(
        &mut self,
        b: &mut impl MsbLookahead,
        ctx: PacketContext,
        coded: &CodedPlane,
        texture: &mut impl Texture,
    ) -> VideoResult<()> {
        let f = VideoPacket::F;
        let header = if self.next == 0 {
            None
        } else {
            Some(b.scope(f.header, |b| PacketHeader::read(b, ctx, self.next))?)
        };
        let mut running = match header {
            Some(h) => h.quant_scale,
            None => NonZeroU8::try_from(coded.vop_quant)
                .map_err(|_| invalid("vop_quant", coded.vop_quant.get()))?,
        };
        let packet_start = self.next;
        self.skip_stuffing(b, ctx)?;
        loop {
            Self::check_prefix(b, ctx)?;
            let index = self.next;
            let mb = b
                .scope_indexed(f.macroblock, index, |b| {
                    let mb = Macroblock::read(
                        b,
                        running,
                        ctx.threshold,
                        ctx.layer.layout.interlaced,
                        ctx.forward,
                    )?;
                    for block in mb.blocks().iter().flatten() {
                        self.coefficients += block.coefficients().len();
                        if self.coefficients > MAX_COEFFICIENTS {
                            return Err(VideoError::Limit {
                                resource: "VOP texture coefficients",
                                limit: MAX_COEFFICIENTS,
                            });
                        }
                    }
                    Ok(mb)
                })
                .ctx(VideoError::Macroblock, |e| {
                    frame!("mpeg_video.macroblock", index).with_reason(e.diagnostic())
                })?;
            running = mb.quant();
            texture.macroblock(coded, packet_start, index, mb)?;
            self.next += 1;
            self.skip_stuffing(b, ctx)?;
            if self.next == ctx.layer.count() {
                stuffing(b)?;
                break;
            }
            if ctx.layer.resync && next_packet(b, coded.macroblocks.len(), ctx.marker_bits())? {
                align(b)?;
                break;
            }
        }
        texture.end_packet(header);
        Ok(())
    }
}

// Peek across the complete next_resync_marker() alignment. A zero
// prefix alone can also be an ordinary MCBPC, or macroblock stuffing.
fn next_packet(b: &impl MsbLookahead, bound: usize, marker_bits: u32) -> VideoResult<bool> {
    if !b.has_bits(1) || b.peek_bits(1)? != 0 {
        return Ok(false);
    }
    let remaining = b.available_bits_up_to(bound) as u32;
    let alignment = (remaining - 1) % 8 + 1;
    let marker = (remaining - alignment).min(marker_bits);
    if marker == 0 {
        return Ok(false);
    }
    // At a byte-bounded EOF the marker may have only its first one or
    // two zero bytes. Let the header report the missing bits at their
    // actual position instead of interpreting alignment as texture.
    let fill = (1u64 << (alignment - 1)) - 1;
    let expected = (fill << marker) | u64::from(marker == marker_bits);
    Ok(b.peek_bits(alignment + marker)? == expected)
}

pub(super) fn read(
    b: &mut impl MsbLookahead,
    layer: Combined,
    prefix: Prefix,
    coded: &CodedPlane,
    texture: &mut impl Texture,
) -> VideoResult<()> {
    let ctx = PacketContext {
        layer,
        prefix,
        threshold: coded.intra_dc_vlc_thr,
        forward: coded.vop_fcode_forward,
    };
    let mut progress = Progress::default();
    let mut packet = 0;
    while progress.next < layer.count() {
        b.scope_indexed(Picture::F.video_packet, packet, |b| {
            progress.read_packet(b, ctx, coded, texture)
        })?;
        packet += 1;
    }
    Ok(())
}
