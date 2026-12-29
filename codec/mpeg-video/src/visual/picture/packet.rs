//! A resynchronisation marker starts a fresh packet. It never licenses
//! skipping, overwriting or synthesising missing macroblocks.
mod window;
use super::{Combined, FutureReference, Macroblock, Mode, Picture, QUANT_BITS, Texture};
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
pub(in crate::visual) use window::Window;
use wire_codec::{BitCursor, FieldSpec, MsbLookahead, WireSchema};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

const RESYNC_PREFIX_BITS: u32 = 16;
const B_MIN_MARKER_BITS: u32 = 18;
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
    /// Repeated forward motion range for predictive and bidirectional VOPs.
    pub vop_fcode_forward: Option<NonZeroU8>,
    /// Repeated backward motion range for bidirectional VOPs.
    pub vop_fcode_backward: Option<NonZeroU8>,
}

#[derive(Clone, Copy)]
struct PacketContext<'a> {
    layer: Combined,
    prefix: Prefix,
    coded: &'a CodedPlane,
}

impl PacketContext<'_> {
    fn marker_bits(self) -> u32 {
        let bits = RESYNC_PREFIX_BITS
            + self
                .coded
                .vop_fcode_forward
                .max(self.coded.vop_fcode_backward)
                .map_or(1, |v| u32::from(v.get()));
        if self.coded.vop_fcode_backward.is_some() {
            bits.max(B_MIN_MARKER_BITS)
        } else {
            bits
        }
    }

    fn address_bits(self) -> u32 {
        (u32::BITS - (self.layer.count() - 1).leading_zeros()).max(1)
    }

    fn stuffing(self) -> Option<(u32, u32)> {
        match self.prefix.coding {
            CodingType::Intra => Some(INTRA_STUFFING),
            CodingType::Predictive => Some(PREDICTIVE_STUFFING),
            CodingType::Bidirectional | CodingType::Sprite => None,
        }
    }

    fn mode(self, texture: &impl Texture, index: u32) -> VideoResult<Mode> {
        Ok(
            match (self.coded.vop_fcode_forward, self.coded.vop_fcode_backward) {
                (None, None) => Mode::Intra,
                (Some(forward), None) => Mode::Predictive(forward),
                (Some(forward), Some(backward)) => {
                    if texture.co_located_not_coded(index)? {
                        Mode::CoLocatedSkip
                    } else {
                        Mode::Bidirectional { forward, backward }
                    }
                }
                (None, Some(_)) => {
                    return Err(VideoError::Missing {
                        syntax: "vop_fcode_forward",
                    });
                }
            },
        )
    }
}

impl HeaderExtension {
    fn repeated_fcode(
        b: &mut impl BitCursor,
        spec: FieldSpec,
        name: &'static str,
        expected: Option<NonZeroU8>,
    ) -> VideoResult<Option<NonZeroU8>> {
        let Some(expected) = expected else {
            return Ok(None);
        };
        let value = plane::fcode(b, spec, name)?;
        if value != expected {
            return Err(b.field_error(spec, invalid(name, value.get())));
        }
        Ok(Some(value))
    }

    fn read(b: &mut impl BitCursor, ctx: PacketContext<'_>) -> VideoResult<Self> {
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
            if value != ctx.coded.intra_dc_vlc_thr {
                return Err(invalid("intra_dc_vlc_thr", v));
            }
            Ok(value)
        })?;
        let vop_fcode_forward = Self::repeated_fcode(
            b,
            f.vop_fcode_forward,
            "vop_fcode_forward",
            ctx.coded.vop_fcode_forward,
        )?;
        let vop_fcode_backward = Self::repeated_fcode(
            b,
            f.vop_fcode_backward,
            "vop_fcode_backward",
            ctx.coded.vop_fcode_backward,
        )?;
        Ok(Self {
            modulo_time_base,
            vop_time_increment,
            vop_coding_type,
            intra_dc_vlc_thr,
            vop_fcode_forward,
            vop_fcode_backward,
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
    fn read(b: &mut impl BitCursor, ctx: PacketContext<'_>, next: u32) -> VideoResult<Self> {
        let f = Self::F;
        start::literal(b, f.resync_marker, ctx.marker_bits(), 1, "resync_marker")?;
        let width = ctx.address_bits();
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
    doc = "Absolute VOP address. A folded run also covers intervening and trailing stuffing."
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

pub(super) struct Collector<'a> {
    pub(super) packets: Vec<VideoPacket>,
    current: Vec<Macroblock>,
    future: Option<&'a FutureReference>,
}

impl<'a> Collector<'a> {
    pub(super) fn new(future: Option<&'a FutureReference>) -> Self {
        Self {
            packets: Vec::new(),
            current: Vec::new(),
            future,
        }
    }
}

impl Texture for Collector<'_> {
    fn co_located_not_coded(&self, index: u32) -> VideoResult<bool> {
        self.future
            .ok_or(VideoError::Missing {
                syntax: "co_located_not_coded",
            })?
            .skipped(index)
    }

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

#[derive(Clone, Copy, Default)]
struct Progress {
    next: u32,
    stuffing: usize,
    coefficients: usize,
}

impl Progress {
    fn skip_stuffing(
        &mut self,
        b: &mut impl MsbLookahead,
        ctx: PacketContext<'_>,
        texture: &mut impl Texture,
    ) -> VideoResult<()> {
        let Some((bits, _)) = ctx.stuffing() else {
            return Ok(());
        };
        let first = self.stuffing;
        while b.has_bits(bits as usize) && b.peek_bits(bits)? == 1 {
            if self.stuffing == MAX_STUFFING {
                return Err(VideoError::Limit {
                    resource: "macroblock stuffing codes",
                    limit: MAX_STUFFING,
                });
            }
            if let Some(window) = texture.window()
                && let Some(after) = window.stuffing(b, ctx, self.stuffing)?
            {
                *self = after;
                continue;
            }
            Self::stuffing_word(b, bits)?;
            self.stuffing += 1;
            if let Some(window) = texture.window() {
                window.end_stuffing(b, ctx, first, *self);
            }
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
    fn check_prefix(b: &mut impl MsbLookahead, ctx: PacketContext<'_>) -> VideoResult<()> {
        let Some((bits, min_prefix)) = ctx.stuffing() else {
            return Ok(());
        };
        if !b.has_bits(bits as usize) {
            let width = b.available_bits_up_to(bits as usize) as u32;
            if width >= min_prefix && b.peek_bits(width)? == 0 {
                Self::stuffing_word(b, bits)?;
            }
        }
        Ok(())
    }

    // An all-skipped B packet can expand a single alignment bit into an
    // entire picture. If only a byte or less remains, no resync can fit.
    // On a bad suffix, confirm there is no coded MB left before asking
    // the normal alignment reader to diagnose it.
    fn check_implicit_tail(
        b: &mut impl MsbLookahead,
        texture: &impl Texture,
        following: std::ops::Range<u32>,
    ) -> VideoResult<()> {
        let bits = b.available_bits_up_to(u8::BITS as usize + 1) as u32;
        if bits > u8::BITS {
            return Ok(());
        }
        if bits != 0 && b.peek_bits(bits)? == alignment_word(bits) {
            return Ok(());
        }
        for index in following {
            if !texture.co_located_not_coded(index)? {
                return Ok(());
            }
        }
        align(b)
    }

    fn read_block(
        &mut self,
        b: &mut impl MsbLookahead,
        ctx: PacketContext<'_>,
        texture: &mut impl Texture,
        packet_start: u32,
        running: NonZeroU8,
    ) -> VideoResult<NonZeroU8> {
        let f = VideoPacket::F;
        Self::check_prefix(b, ctx)?;
        let index = self.next;
        let mb = b
            .scope_indexed(f.macroblock, index, |b| {
                let mb = Macroblock::read(
                    b,
                    running,
                    ctx.coded.intra_dc_vlc_thr,
                    ctx.layer.layout.interlaced,
                    ctx.mode(texture, index)?,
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
        if index == packet_start && mb.kind() == super::MacroblockType::CoLocatedSkip {
            Self::check_implicit_tail(b, texture, index + 1..ctx.layer.count())?;
        }
        let quant = mb.quant();
        texture.macroblock(ctx.coded, packet_start, index, mb)?;
        self.next += 1;
        self.skip_stuffing(b, ctx, texture)?;
        Ok(quant)
    }

    fn read_packet(
        &mut self,
        b: &mut impl MsbLookahead,
        ctx: PacketContext<'_>,
        texture: &mut impl Texture,
    ) -> VideoResult<()> {
        let coded = ctx.coded;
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
        self.skip_stuffing(b, ctx, texture)?;
        loop {
            if let Some(window) = texture.window()
                && let Some((after, quant)) = window.block(b, ctx, self.next)?
            {
                *self = after;
                running = quant;
            } else {
                running = self.read_block(b, ctx, texture, packet_start, running)?;
                if let Some(window) = texture.window() {
                    window.end_block(b, ctx, packet_start, *self, running);
                }
            }
            if self.next == ctx.layer.count() {
                stuffing(b)?;
                break;
            }
            if ctx.layer.resync && next_packet(b, coded.macroblocks.len(), ctx, texture, self.next)?
            {
                align(b)?;
                break;
            }
        }
        texture.end_packet(header);
        Ok(())
    }
}

// Zero followed by ones through the byte boundary (one to eight bits).
fn alignment_word(width: u32) -> u64 {
    (1u64 << (width - 1)) - 1
}

// Peek across the complete next_resync_marker() alignment. A zero
// prefix alone can also be an ordinary MCBPC, or macroblock stuffing.
fn next_packet(
    b: &impl MsbLookahead,
    bound: usize,
    ctx: PacketContext<'_>,
    texture: &impl Texture,
    next: u32,
) -> VideoResult<bool> {
    let marker_bits = ctx.marker_bits();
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
    let fill = alignment_word(alignment);
    let expected = (fill << marker) | u64::from(marker == marker_bits);
    let header = alignment + marker;
    if b.peek_bits(header)? != expected {
        return Ok(false);
    }
    // Several co-located skips can share this exact bit position. Defer
    // the boundary only while the next address is implicitly skipped and
    // the marker announces a later address. PacketHeader owns the read
    // and rejects gaps, duplicates and truncated fields in either case.
    let width = ctx.address_bits();
    if ctx.coded.vop_fcode_backward.is_some()
        && marker == marker_bits
        && remaining >= header + width
        && texture.co_located_not_coded(next)?
    {
        let announced = b.peek_bits(header + width)? & ((1 << width) - 1);
        if (u64::from(next) + 1..u64::from(ctx.layer.count())).contains(&announced) {
            return Ok(false);
        }
    }
    Ok(true)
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
        coded,
    };
    let mut progress = Progress::default();
    let mut packet = 0;
    while progress.next < layer.count() {
        if let Some(window) = texture.window()
            && let Some((after, next)) = window.packet(b, ctx, packet)?
        {
            progress = after;
            packet = next;
            continue;
        }
        let start = progress.next;
        b.scope_indexed(Picture::F.video_packet, packet, |b| {
            progress.read_packet(b, ctx, texture)
        })?;
        if let Some(window) = texture.window() {
            window.end_packet(b, ctx, packet, start, progress);
        }
        packet += 1;
    }
    Ok(())
}
