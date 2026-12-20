// Decoder source from fabric_av1 0.1.3, revision 8ec0e58c71f9ec6f80bdbcce8ca5e70974de0d3a.
// https://github.com/Wyrdloom/FabricMedia (MIT). Original codec notices are kept alongside this module.
//! Fabric Media's AV1 decoder, ported to safe Rust: AV1 main and high profiles to YUV pictures.
//!
//! The decoder follows the decoding process of the AV1 specification ("AV1 Bitstream & Decoding Process
//! Specification", the Alliance for Open Media), section by section, with its tables taken from the
//! specification's text by `gen_tables.py`; where the specification left a question, libaom's decoder (Copyright
//! (c) 2016, Alliance for Open Media, BSD-2-Clause, with the Alliance for Open Media Patent License 1.0) was the
//! reference. Those notices are `LICENSE-AV1` and `PATENTS-AV1` beside this module.
//!
//! It decodes the main profile (8 and 10-bit 4:2:0 and monochrome) and the high profile (4:4:4): OBUs in the
//! low-overhead format (operating point 0; metadata, padding and tile lists skipped), sequence and frame headers,
//! tile groups and frames, the symbol decoder with CDF adaptation, superblocks of 64 or 128 and every partition,
//! intra prediction (directional with the edge filter and upsampling, smooth, Paeth, chroma from luma, palettes,
//! intra block copy, filter intra), inter prediction (single and compound references, dual and switchable
//! interpolation filters, local and global warped motion, OBMC, wedge and difference-weighted compound,
//! inter-intra, distance weights, scaled references), motion vector prediction with the projected motion field,
//! segmentation, quantizer and loop filter deltas, every transform (4x4 to 64x64, DCT, ADST, flipped ADST,
//! identity, Walsh-Hadamard for lossless, reduced sets), quantizer matrices, the loop filter, CDEF, loop
//! restoration (Wiener and self-guided), super-resolution, film grain synthesis (applied, as libaom and dav1d
//! output it), the eight reference slots with `show_existing_frame` and short reference signalling, and order
//! hints. The professional profile (12-bit and 4:2:2) and the length-delimited format of Annex B are refused.
//!
//! [`Decoder::decode`] takes one temporal unit as WebM, MP4 or IVF carry it
//! and gives the pictures it shows. [`Av1CodecConfigurationRecord`] reads the configuration record Matroska and MP4 carry, whose
//! OBUs [`Decoder::decode`] also takes. Decoding is bit-exact with libaom and dav1d.

// The decoding process is written with the specification's indexed loops, so the port reads against it
#![allow(clippy::needless_range_loop)]

/// Third-party notices for binaries distributing this decoder.
pub const NOTICES: &str = concat!(
    "fabric_av1 (instrumented)\n",
    include_str!("LICENSE-MIT"),
    "\n",
    include_str!("LICENSE-AV1"),
    "\n",
    include_str!("PATENTS-AV1"),
);

mod cdef;
mod cdfs;
mod consts;
mod default_cdfs;
mod film_grain;
mod frame;
mod frame_header;
pub mod inspect;
mod inter;
mod intra;
mod loop_filter;
mod modes;
mod motion_field;
mod mvpred;
mod picture;
mod recon;
mod refs;
mod residual;
mod restoration;
mod sequence;
mod superres;
mod symbol;
mod syntax;
mod tables;
mod tile;
mod transform;

#[cfg(test)]
mod wire_tests;

use std::sync::Arc;

use crate::{
    av1c::{Av1CodecConfigurationRecord, Av1SequenceConfig},
    errors::Av1CodecError,
    obu::{Av1Obu, Av1ObuHeader, Av1ObuStream, Av1ObuType},
};
use cdfs::Cdfs;
use consts::*;
use frame::{FrameBuf, FrameState, LrUnit};
use frame_header::{FrameHeader, byte_alignment};
use inspect::{Capture, Inspection, Request, Unit, check};
pub use picture::{Picture, Samples};
use refs::{RefSlot, SavedFrame};
use sequence::SequenceHeader;
use syntax::Payload;
use tile::{TileBounds, TileDecoder};
use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireCodecError, WireDecode, WireDecodeWith,
    WireInspect, WireInspectWith,
};

/// The most pixels a frame may have (8192 by 8192, past every AV1 level): a sequence header that names no level can
/// say 16384 by 16384, which would ask for gigabytes before a single block was read.
pub const MOST_PIXELS: usize = 8192 * 8192;

/// The most frames a temporal unit may show: it shows one for each spatial layer, of which a stream has four at
/// most, and twice that leaves room for units packed loosely.
const MOST_SHOWN: usize = 8;

/// Why a temporal unit couldn't be decoded.
#[derive(Debug, thiserror::Error)]
pub enum Av1Error {
    #[error("{0}")]
    Wire(#[from] WireCodecError),
    #[error("{0}")]
    Syntax(#[from] Av1CodecError),
    #[error("AV1 decode cancelled")]
    Cancelled,
    #[error("The AV1 video ends in the middle of a frame.")]
    Truncated,
    #[error("The AV1 video starts without its sequence header.")]
    NoSequenceHeader,
    #[error("The AV1 configuration requires replay of additional OBUs.")]
    UnsupportedConfiguration,
    #[error("The AV1 video does not start with a key frame.")]
    NoKeyFrame,
    #[error("The AV1 video's frames are too large to show: {width} by {height}.")]
    TooLarge { width: u32, height: u32 },
    #[error("This AV1 video cannot be played: {0}.")]
    Unsupported(&'static str),
    #[error("The AV1 video is damaged: {0}.")]
    Corrupt(&'static str),
}

/// One bounded picture OBU. The decoder owns the evolving reference slots,
/// CDF context and any pending frame across successive tile groups.
pub struct ObuRequest<'a> {
    pub decoder: &'a mut Decoder,
    pub capture: Capture,
    pub render: bool,
    pub cancelled: &'a mut dyn FnMut() -> bool,
}

/// A header can begin a frame without producing an output. A redisplay or
/// the last group delivers exactly one completed unit.
pub struct DecodedObu {
    pub unit: Option<Unit>,
}

impl WireDecodeWith<ObuRequest<'_>> for DecodedObu {
    type Error = Av1Error;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        ctx: ObuRequest<'_>,
    ) -> Result<Self, Av1Error> {
        Self::decode_wire_with(c, ctx)
    }
}
impl WireInspectWith<ObuRequest<'_>> for DecodedObu {
    type Error = Av1Error;
    const SCHEMA: &'static StructSchema = &Av1Obu::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: ObuRequest<'_>) -> Result<Self, Av1Error> {
        let mut request = Request {
            capture: ctx.capture,
            render: ctx.render,
            cancelled: ctx.cancelled,
            unit: None,
        };
        ctx.decoder.process(c, &mut request, true)?;
        Ok(Self { unit: request.unit })
    }
}

/// The frame being decoded, between its header and its last tile.
struct InProgress {
    hdr: FrameHeader,
    st: FrameState,
    cdfs: Box<Cdfs>,
    saved_cdfs: Option<Box<Cdfs>>,
    next_tile: usize,
}

/// Decodes an AV1 stream one temporal unit at a time, keeping the sequence header and the reference frames.
pub struct Decoder {
    seq: Option<SequenceHeader>,
    refs: Box<[RefSlot; 8]>,
    frame: Option<Box<InProgress>>,
    have_key_frame: bool,
}

impl Av1SequenceConfig {
    /// Check decoder support without allocating a decoder or reference slots.
    pub fn validate_decode(&self) -> Result<(), Av1Error> {
        if self.requires_replay() {
            return Err(Av1Error::UnsupportedConfiguration);
        }
        self.sequence().validate_decode()
    }
}

impl TryFrom<&Av1SequenceConfig> for Decoder {
    type Error = Av1Error;

    fn try_from(config: &Av1SequenceConfig) -> Result<Self, Av1Error> {
        config.validate_decode()?;
        Ok(Self {
            seq: Some(config.sequence().clone()),
            ..Self::new()
        })
    }
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder::new()
    }
}

impl Decoder {
    /// A decoder waiting for a sequence header and its first key frame.
    pub fn new() -> Decoder {
        Decoder {
            seq: None,
            refs: Box::new(std::array::from_fn(|_| RefSlot::default())),
            frame: None,
            have_key_frame: false,
        }
    }

    /// A decoder set up from an `av1C` configuration record (Matroska's CodecPrivate, MP4's `av1C` box), whose
    /// OBUs hold the sequence header.
    pub fn from_av1c(record: &[u8]) -> Result<Decoder, Av1Error> {
        let config = Av1CodecConfigurationRecord::decode_exact(record)?;
        match config.sequence_config()? {
            Some(config) => Self::try_from(&config),
            None => Ok(Self::new()),
        }
    }

    /// Decodes one temporal unit (OBUs in the low-overhead format, as WebM, MP4 and IVF carry them) and gives the
    /// pictures it shows, in order: usually one, none for a unit of frames not shown yet. A damaged unit gives an
    /// error or damaged pictures, never a panic; decoding can go on from the next unit (cleanly from the next key
    /// frame).
    pub fn decode(&mut self, temporal_unit: &[u8]) -> Result<Vec<Picture>, Av1Error> {
        let mut pictures = Vec::new();
        let mut c = ByteReader::from_slice(temporal_unit);
        let mut count = 0;
        while c.has_remaining() {
            count += 1;
            Av1ObuStream::check_count(count)?;
            let mut request = Request {
                capture: Capture::Off,
                render: true,
                cancelled: &mut || false,
                unit: None,
            };
            self.process(&mut c, &mut request, false)?;
            if let Some(picture) = request.unit.and_then(|u| u.display) {
                if pictures.len() == MOST_SHOWN {
                    return Err(Av1Error::Corrupt(
                        "a temporal unit shows more frames than it can",
                    ));
                }
                pictures.push(picture);
            }
        }
        Ok(pictures)
    }

    /// Feed exactly one indexed picture OBU, including its envelope.
    pub fn decode_obu(
        &mut self,
        data: Bytes,
        capture: Capture,
        render: bool,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Unit>, Av1Error> {
        let result = DecodedObu::decode_with_exact(
            data,
            ObuRequest {
                decoder: self,
                capture,
                render,
                cancelled,
            },
        )?;
        Ok(result.unit)
    }

    fn process(
        &mut self,
        c: &mut impl ByteCursor,
        request: &mut Request<'_>,
        indexed: bool,
    ) -> Result<(), Av1Error> {
        let result = self.read_obu(c, request, indexed);
        if result.is_err() {
            self.frame = None;
        }
        result
    }

    fn read_obu(
        &mut self,
        c: &mut impl ByteCursor,
        request: &mut Request<'_>,
        indexed: bool,
    ) -> Result<(), Av1Error> {
        check(request.cancelled)?;
        let (header, len) = Av1Obu::read_envelope(c)?;
        if indexed {
            if !matches!(
                header.obu_type,
                Av1ObuType::Frame
                    | Av1ObuType::FrameHeader
                    | Av1ObuType::TileGroup
                    | Av1ObuType::RedundantFrameHeader
            ) {
                return Err(Av1Error::Corrupt("expected one frame or tile group OBU"));
            }
            if len < c.remaining() {
                return Err(WireCodecError::TrailingBytes(c.remaining() - len).into());
            }
        }
        c.sub_bytes(Payload::F.payload, len, |body| {
            self.payload(body, header, request)?;
            if body.has_remaining() {
                return Err(WireCodecError::TrailingBytes(body.remaining()).into());
            }
            Ok(())
        })
    }

    fn payload(
        &mut self,
        c: &mut impl ByteCursor,
        header: Av1ObuHeader,
        request: &mut Request<'_>,
    ) -> Result<(), Av1Error> {
        use Av1ObuType::*;
        if let Some(seq) = &self.seq
            && !matches!(header.obu_type, SequenceHeader | TemporalDelimiter)
            && let Some(ext) = header.extension
            && seq.tools.operating_point_idc_0 != 0
        {
            let idc = seq.tools.operating_point_idc_0;
            if (idc >> ext.temporal_id.get()) & 1 == 0
                || (idc >> (ext.spatial_id.get() + 8)) & 1 == 0
            {
                c.remaining_bytes(Payload::F.excluded_layer);
                return Ok(());
            }
        }
        match header.obu_type {
            SequenceHeader => {
                let seq = crate::seq::Av1SequenceHeader::decode_wire(c)?;
                seq.validate_decode()?;
                if self.frame.is_some() {
                    return Err(Av1Error::Corrupt(
                        "sequence header interrupts a pending frame",
                    ));
                }
                if self.seq.as_ref().is_some_and(|s| {
                    s.color_config != seq.color_config
                        || s.tools.use_128x128_superblock != seq.tools.use_128x128_superblock
                }) {
                    *self.refs = std::array::from_fn(|_| RefSlot::default());
                    self.have_key_frame = false;
                }
                self.seq = Some(seq);
            }
            TemporalDelimiter => {
                if self.frame.is_some() {
                    return Err(Av1Error::Corrupt(
                        "temporal delimiter interrupts a pending frame",
                    ));
                }
            }
            RedundantFrameHeader if self.frame.is_some() => {
                let sequence = self.seq.as_ref().ok_or(Av1Error::NoSequenceHeader)?;
                let redundant = frame_header::FrameHeader::parse(c, sequence, &self.refs, header)?;
                if self
                    .frame
                    .as_ref()
                    .is_some_and(|pending| pending.hdr != redundant)
                {
                    return Err(Av1Error::Corrupt(
                        "a redundant header differs from the frame header",
                    ));
                }
            }
            FrameHeader | RedundantFrameHeader | Frame => {
                if self.frame.is_some() {
                    return Err(Av1Error::Corrupt("frame header interrupts a pending frame"));
                }
                self.frame_header(c, header, request)?;
                if header.obu_type == Frame {
                    self.tile_group(c, request, true)?;
                }
            }
            TileGroup => self.tile_group(c, request, false)?,
            Metadata => {
                c.remaining_bytes(Payload::F.metadata);
            }
            Padding => {
                c.remaining_bytes(Payload::F.padding);
            }
            TileList => {
                c.remaining_bytes(Payload::F.tile_list);
            }
            _ => {
                c.remaining_bytes(Payload::F.reserved_obu);
            }
        }
        Ok(())
    }

    fn frame_header(
        &mut self,
        c: &mut impl ByteCursor,
        obu: Av1ObuHeader,
        request: &mut Request<'_>,
    ) -> Result<(), Av1Error> {
        let Some(seq) = &self.seq else {
            return Err(Av1Error::NoSequenceHeader);
        };
        let h = FrameHeader::parse(c, seq, &self.refs, obu)?;
        if !self.have_key_frame && (h.show_existing_frame || h.frame_type != KEY_FRAME) {
            return Err(Av1Error::NoKeyFrame);
        }
        if h.show_existing_frame {
            let mut slot = self.refs[h.frame_to_show_map_idx].clone();
            let Some(saved) = &slot.frame else {
                return Err(Av1Error::Corrupt("it shows a frame that was never decoded"));
            };
            let display = request
                .render
                .then(|| {
                    output(
                        seq,
                        &saved.buf,
                        slot.upscaled_width as usize,
                        slot.frame_height as usize,
                        &h.film_grain,
                        request.cancelled,
                    )
                })
                .transpose()?;
            check(request.cancelled)?;
            request.unit = Some(Unit {
                header: h,
                reference: saved.buf.clone(),
                display,
                used_slots: 0,
                inspection: None,
            });
            if slot.frame_type == KEY_FRAME {
                // The reference frame loading process, then every slot refreshed with it
                slot.showable = false;
                for r in self.refs.iter_mut() {
                    *r = slot.clone();
                }
            }
            return Ok(());
        }
        seq.check_size(h.upscaled_width, h.frame_height)?;
        let sb = if seq.tools.use_128x128_superblock {
            128
        } else {
            64
        };
        let padded_area = (h.upscaled_width as usize).next_multiple_of(sb)
            * (h.frame_height as usize).next_multiple_of(sb);
        if padded_area > 4096 * 2304 {
            return Err(Av1Error::TooLarge {
                width: h.upscaled_width,
                height: h.frame_height,
            });
        }
        check(request.cancelled)?;
        let (sx, sy) = (
            usize::from(seq.color_config.subsampling_x),
            usize::from(seq.color_config.subsampling_y),
        );
        let cur = FrameBuf::new(
            h.frame_width as usize,
            h.frame_height as usize,
            sb,
            seq.color_config.num_planes(),
            sx,
            sy,
            seq.color_config.bit_depth.as_u8(),
        );
        let mut st = FrameState::new(cur, h.mi_rows, h.mi_cols, sb / 4);
        if request.capture != Capture::Off {
            st.inspection = Some(Inspection::begin(
                request.capture,
                sb,
                &st.cur,
                &h,
                &self.refs,
            ));
        }
        for plane in 0..seq.color_config.num_planes() {
            if h.frame_restoration_type[plane] != RESTORE_NONE {
                let (px, py) = if plane > 0 {
                    (sx as u32, sy as u32)
                } else {
                    (0, 0)
                };
                let unit = h.loop_restoration_size[plane];
                st.lr_rows[plane] =
                    restoration::count_units(unit, round2(h.frame_height as i32, py) as usize);
                st.lr_cols[plane] =
                    restoration::count_units(unit, round2(h.upscaled_width as i32, px) as usize);
                st.lr[plane] = vec![LrUnit::default(); st.lr_rows[plane] * st.lr_cols[plane]];
            }
        }
        let cdfs = if h.past_independence {
            Cdfs::new(h.base_q_idx)
        } else {
            let prev = &self.refs[h.ref_frame_idx[usize::from(h.primary_ref_frame)]];
            let Some(saved) = &prev.frame else {
                return Err(Av1Error::Corrupt(
                    "a frame loads its state from a frame that was never decoded",
                ));
            };
            let mut c = saved.cdfs.clone();
            c.clear_counts();
            // load_previous_segment_ids
            if h.segmentation_enabled && prev.mi_rows == h.mi_rows && prev.mi_cols == h.mi_cols {
                for row in 0..h.mi_rows {
                    let src = &saved.segment_ids[row * h.mi_cols..(row + 1) * h.mi_cols];
                    st.prev_segment_ids[row * st.mi_stride..row * st.mi_stride + h.mi_cols]
                        .copy_from_slice(src);
                }
            }
            c
        };
        if h.use_ref_frame_mvs {
            motion_field::estimate(&mut st, &h, seq, &self.refs, request.cancelled)?;
        }
        self.frame = Some(Box::new(InProgress {
            hdr: h,
            st,
            cdfs,
            saved_cdfs: None,
            next_tile: 0,
        }));
        Ok(())
    }

    fn tile_group(
        &mut self,
        c: &mut impl ByteCursor,
        request: &mut Request<'_>,
        combined: bool,
    ) -> Result<(), Av1Error> {
        let Some(seq) = &self.seq else {
            return Err(Av1Error::NoSequenceHeader);
        };
        let Some(f) = self.frame.as_mut() else {
            return Err(Av1Error::Corrupt("tiles came without a frame header"));
        };
        let t = &f.hdr.tile;
        let num_tiles = t.cols * t.rows;
        let (start, end) = if num_tiles > 1 {
            c.msb_prefix::<4, _, _, Av1Error, _>(Payload::F.tile_group_header, |r| {
                let explicit =
                    r.try_map_bit(Payload::F.tile_start_and_end_present_flag, |set| {
                        if combined && set {
                            Err(Av1Error::Corrupt("a frame OBU must contain all tiles"))
                        } else {
                            Ok(set)
                        }
                    })?;
                let range = if explicit {
                    let bits = t.cols_log2 + t.rows_log2;
                    let start = r.u32_bits(Payload::F.tg_start, bits)? as usize;
                    let end = r.u32_bits(Payload::F.tg_end, bits)? as usize;
                    if start != f.next_tile {
                        return Err(r.field_error(
                            Payload::F.tg_start,
                            Av1Error::Corrupt("tile groups are out of order"),
                        ));
                    }
                    if end < start || end >= num_tiles {
                        return Err(r.field_error(
                            Payload::F.tg_end,
                            Av1Error::Corrupt("invalid last tile"),
                        ));
                    }
                    (start, end)
                } else {
                    (0, num_tiles - 1)
                };
                byte_alignment(r)?;
                Ok(range)
            })?
        } else {
            (0, 0)
        };
        if start != f.next_tile {
            return Err(Av1Error::Corrupt("tile groups are out of order"));
        }
        for tile_num in start..=end {
            let ix = tile_num as u32;
            let size = if tile_num == end {
                c.remaining()
            } else {
                let field = Payload::F.tile_size_minus_1;
                let value = match t.tile_size_bytes {
                    1 => u32::from(c.u8_indexed(field, ix)?),
                    2 => u32::from(c.u16_le_indexed(field, ix)?),
                    3 => c.u24_le_indexed(field, ix)?,
                    4 => c.u32_le_indexed(field, ix)?,
                    _ => return Err(Av1Error::Corrupt("invalid tile size field width")),
                };
                (value as usize)
                    .checked_add(1)
                    .ok_or(Av1Error::Corrupt("tile size overflow"))?
            };
            let (tile_data, arithmetic) = c.take_partition(Payload::F.tile_data, Some(ix), size)?;
            let (row, col) = (tile_num / t.cols, tile_num % t.cols);
            let bounds = TileBounds {
                row_start: t.mi_row_starts[row],
                row_end: t.mi_row_starts[row + 1],
                col_start: t.mi_col_starts[col],
                col_end: t.mi_col_starts[col + 1],
            };
            let mut cdf = f.cdfs.clone();
            if let Some(trace) = &mut f.st.inspection {
                trace.tile = tile_num as u16;
            }
            let mut tile = TileDecoder::new(
                seq, &f.hdr, &mut f.st, &self.refs, &tile_data, &mut cdf, bounds,
            );
            tile.sd.trace = arithmetic;
            let result = tile.decode_tile(request.cancelled).and_then(|_| {
                if tile.sd.valid_end() {
                    Ok(())
                } else {
                    Err(Av1Error::Corrupt("invalid tile trailing bits"))
                }
            });
            c.finish_partition(std::mem::take(&mut tile.sd.trace));
            result?;
            if tile_num == t.context_update_tile_id {
                f.saved_cdfs = Some(cdf);
            }
        }
        if let Some(trace) = &mut f.st.inspection {
            trace.group += 1;
        }
        f.next_tile = end + 1;
        if end == num_tiles - 1 {
            let Some(f) = self.frame.take() else {
                return Ok(());
            };
            self.finish_frame(*f, request)?;
        }
        Ok(())
    }

    /// The decode frame wrapup process: the loop filters, then the reference slots, then the output.
    fn finish_frame(&mut self, f: InProgress, request: &mut Request<'_>) -> Result<(), Av1Error> {
        let Some(seq) = &self.seq else {
            return Err(Av1Error::NoSequenceHeader);
        };
        let InProgress {
            hdr: h,
            mut st,
            mut cdfs,
            saved_cdfs,
            ..
        } = f;
        let mut trace = st.inspection.take();
        let mut samples = trace.as_mut().and_then(|i| i.samples.as_mut());
        if let Some(s) = &mut samples {
            s.before = st.cur.clone();
        }
        if h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0 {
            loop_filter::filter_frame(&mut st, &h, seq, request.cancelled)?;
            if let Some(s) = &mut samples {
                s.deblocked = Some(st.cur.clone());
            }
        }
        let sb = if seq.tools.use_128x128_superblock {
            128
        } else {
            64
        };
        let cdef = cdef::cdef_frame(&st, &h, seq, request.cancelled)?;
        if let Some(s) = &mut samples {
            s.enhanced = cdef.clone();
        }
        let final_frame = if h.use_superres || h.uses_lr {
            let up_cur = if h.use_superres {
                superres::upscale(&st.cur, &h, sb, request.cancelled)?
            } else {
                st.cur.clone()
            };
            let up_cdef = match &cdef {
                Some(c) if h.use_superres => superres::upscale(c, &h, sb, request.cancelled)?,
                Some(c) => c.clone(),
                None => up_cur.clone(),
            };
            if h.use_superres
                && let Some(s) = &mut samples
            {
                s.upscaled = Some(up_cdef.clone());
            }
            let mut lr = up_cdef.clone();
            restoration::restore_frame(&st, &h, &up_cdef, &up_cur, &mut lr, request.cancelled)?;
            lr
        } else {
            match cdef {
                Some(c) => c,
                None => st.cur.clone(),
            }
        };
        let (mf_ref_frames, mf_mvs) =
            motion_field::store(&st, &h, seq, &self.refs, request.cancelled)?;
        if h.segmentation_enabled && !h.segmentation_update_map {
            st.segment_ids.copy_from_slice(&st.prev_segment_ids);
        }
        let mut segment_ids = Vec::with_capacity(h.mi_rows * h.mi_cols);
        for row in 0..h.mi_rows {
            segment_ids.extend_from_slice(
                &st.segment_ids[row * st.mi_stride..row * st.mi_stride + h.mi_cols],
            );
        }
        if !h.disable_frame_end_update_cdf
            && let Some(saved) = saved_cdfs
        {
            cdfs = saved;
        }
        let width = h.upscaled_width as usize;
        let height = h.frame_height as usize;
        check(request.cancelled)?;
        let display = (request.render && h.show_frame)
            .then(|| {
                output(
                    seq,
                    &final_frame,
                    width,
                    height,
                    &h.film_grain,
                    request.cancelled,
                )
            })
            .transpose()?;
        check(request.cancelled)?;
        let reference = Arc::new(final_frame);
        let saved = Arc::new(SavedFrame {
            buf: reference.clone(),
            mf_ref_frames,
            mf_mvs,
            segment_ids,
            cdfs,
        });
        let slot = RefSlot {
            valid: true,
            showable: h.showable_frame,
            frame_id: h.current_frame_id,
            upscaled_width: h.upscaled_width,
            frame_height: h.frame_height,
            render_width: h.render_width,
            render_height: h.render_height,
            mi_cols: h.mi_cols,
            mi_rows: h.mi_rows,
            frame_type: h.frame_type,
            bit_depth: seq.color_config.bit_depth.as_u8(),
            subsampling: (
                seq.color_config.subsampling_x,
                seq.color_config.subsampling_y,
            ),
            order_hint: h.order_hint,
            saved_order_hints: h.order_hints,
            gm_params: h.gm_params,
            loop_filter_ref_deltas: h.loop_filter_ref_deltas,
            loop_filter_mode_deltas: h.loop_filter_mode_deltas,
            seg: h.seg,
            film_grain: h.film_grain.clone(),
            frame: Some(saved),
        };
        if h.frame_type == KEY_FRAME {
            self.have_key_frame = true;
        }
        for i in 0..NUM_REF_FRAMES {
            if (h.refresh_frame_flags >> i) & 1 == 1 {
                self.refs[i] = slot.clone();
            } else if !h.valid_slots[i] {
                self.refs[i] = RefSlot::default();
            }
        }
        if let Some(i) = &mut trace {
            i.cdef_idx = st.cdef_idx;
            i.cdef_stride = st.cdef_stride;
            i.restoration = st.lr;
            i.lr_cols = st.lr_cols;
            i.lr_rows = st.lr_rows;
        }
        request.unit = Some(Unit {
            header: h,
            reference,
            display,
            used_slots: st.used_slots,
            inspection: trace,
        });
        Ok(())
    }
}

/// The output process: the frame cropped to its size, with film grain added when the frame asks for it.
fn output(
    seq: &SequenceHeader,
    f: &FrameBuf,
    width: usize,
    height: usize,
    grain: &frame_header::FilmGrainParams,
    request_cancelled: &mut dyn FnMut() -> bool,
) -> Result<Picture, Av1Error> {
    let matrix = seq.color_config.matrix_coefficients.as_u8();
    let full = seq.color_config.color_range;
    let strides = [
        f.planes[0].stride,
        f.planes.get(1).map_or(0, |p| p.stride),
        f.planes.get(2).map_or(0, |p| p.stride),
    ];
    if seq.film_grain_params_present && grain.apply_grain {
        let mut y = f.planes[0].data.clone();
        let mut u = f.planes.get(1).map_or(Vec::new(), |p| p.data.clone());
        let mut v = f.planes.get(2).map_or(Vec::new(), |p| p.data.clone());
        let mut t = film_grain::GrainTarget {
            planes: [&mut y, &mut u, &mut v],
            strides,
            width,
            height,
            num_planes: f.planes.len(),
            sub_x: f.sub_x,
            sub_y: f.sub_y,
            bit_depth: u32::from(f.bit_depth),
            matrix_coefficients: matrix,
        };
        film_grain::apply(grain, &mut t, request_cancelled)?;
        return Ok(Picture::from_planes(
            [&y, &u, &v],
            strides,
            f,
            width,
            height,
            matrix,
            full,
        ));
    }
    let empty: &[u16] = &[];
    let plane = |i: usize| f.planes.get(i).map_or(empty, |p| &p.data[..]);
    Ok(Picture::from_planes(
        [plane(0), plane(1), plane(2)],
        strides,
        f,
        width,
        height,
        matrix,
        full,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_read_as_sentences() {
        assert_eq!(
            Av1Error::Truncated.to_string(),
            "The AV1 video ends in the middle of a frame."
        );
        assert_eq!(
            Av1Error::Corrupt("a tile's data ends too soon").to_string(),
            "The AV1 video is damaged: a tile's data ends too soon."
        );
        assert_eq!(
            Av1Error::TooLarge {
                width: 20000,
                height: 10
            }
            .to_string(),
            "The AV1 video's frames are too large to show: 20000 by 10."
        );
    }

    #[test]
    fn frames_need_a_sequence_header_first() {
        let mut d = Decoder::new();
        // A frame header OBU with no sequence header before it
        assert!(matches!(
            d.decode(&[0x1a, 0x01, 0x10]),
            Err(Av1Error::NoSequenceHeader)
        ));
        // Temporal delimiters and padding alone decode to nothing
        assert!(d.decode(&[0x12, 0, 0x7a, 1, 0]).unwrap().is_empty());
    }

    /// A small pseudo-random generator for damaging data the same way each run.
    fn noise(seed: &mut u32) -> u8 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        (*seed >> 24) as u8
    }

    #[test]
    fn random_obus_never_panic() {
        let mut seed = 0x1234_5678;
        for len in [1usize, 2, 5, 20, 100, 1000] {
            for _ in 0..50 {
                let data: Vec<u8> = (0..len).map(|_| noise(&mut seed)).collect();
                let mut d = Decoder::new();
                let _ = d.decode(&data);
            }
        }
    }
}
