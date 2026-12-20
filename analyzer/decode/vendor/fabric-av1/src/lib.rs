//! Fabric Media's AV1 decoder, ported to safe Rust: AV1 main and high profiles to YUV pictures.
//!
//! The decoder follows the decoding process of the AV1 specification ("AV1 Bitstream & Decoding Process
//! Specification", the Alliance for Open Media), section by section, with its tables taken from the
//! specification's text by `gen_tables.py`; where the specification left a question, libaom's decoder (Copyright
//! (c) 2016, Alliance for Open Media, BSD-2-Clause, with the Alliance for Open Media Patent License 1.0) was the
//! reference. Those notices are `LICENSE-AV1` and `PATENTS-AV1` beside this crate.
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
//! and gives the pictures it shows. [`read_av1c`] reads the configuration record Matroska and MP4 carry, whose
//! OBUs [`Decoder::decode`] also takes. Decoding is bit-exact with libaom and dav1d.

// The decoding process is written with the specification's indexed loops, so the port reads against it
#![allow(clippy::needless_range_loop)]

mod bits;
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
mod obu;
mod picture;
mod recon;
mod refs;
mod residual;
mod restoration;
mod sequence;
mod superres;
mod symbol;
mod tables;
mod tile;
mod transform;

use std::fmt;
use std::sync::Arc;

use bits::BitReader;
use cdfs::Cdfs;
use consts::*;
use frame::{FrameBuf, FrameState, LrUnit};
use frame_header::{FrameHeader, ObuIds};
use inspect::{Capture, Inspection, Request, Unit, check};
pub use obu::{Av1Config, read_av1c};
pub use picture::{Picture, Samples};
use refs::{RefSlot, SavedFrame};
use sequence::SequenceHeader;
use tile::{TileBounds, TileDecoder};

/// The most pixels a frame may have (8192 by 8192, past every AV1 level): a sequence header that names no level can
/// say 16384 by 16384, which would ask for gigabytes before a single block was read.
pub const MOST_PIXELS: usize = 8192 * 8192;

/// The most frames a temporal unit may show: it shows one for each spatial layer, of which a stream has four at
/// most, and twice that leaves room for units packed loosely.
const MOST_SHOWN: usize = 8;

/// Why a temporal unit couldn't be decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Av1Error {
    Cancelled,
    /// The data ends before what it says it holds.
    Truncated,
    /// A frame came before any sequence header.
    NoSequenceHeader,
    /// The first frame given wasn't a key frame, so there's nothing for it to build on.
    NoKeyFrame,
    /// A frame larger than this decoder makes (16384 a side, [`MOST_PIXELS`] in all) or than the stream's level
    /// allows.
    TooLarge {
        width: u32,
        height: u32,
    },
    /// Something this decoder doesn't do: what, in words.
    Unsupported(&'static str),
    /// Something that can't be right: what, in words.
    Corrupt(&'static str),
}

impl fmt::Display for Av1Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Av1Error::Cancelled => write!(f, "AV1 decode cancelled"),
            Av1Error::Truncated => write!(f, "The AV1 video ends in the middle of a frame."),
            Av1Error::NoSequenceHeader => write!(
                f,
                "The AV1 video starts without its sequence header, so it can't be shown."
            ),
            Av1Error::NoKeyFrame => write!(
                f,
                "The AV1 video doesn't start with a key frame, so it can't be shown from there."
            ),
            Av1Error::TooLarge { width, height } => write!(
                f,
                "The AV1 video's frames are too large to show: {width} by {height}."
            ),
            Av1Error::Unsupported(what) => write!(f, "This AV1 video can't be played: {what}."),
            Av1Error::Corrupt(what) => write!(f, "The AV1 video is damaged: {what}."),
        }
    }
}

impl std::error::Error for Av1Error {}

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
    seen_frame_header: bool,
    have_key_frame: bool,
}

/// A sequence accepted by the indexed inspection path. A capability
/// query can validate it without allocating a decoder or reference slots.
pub struct Configuration(SequenceHeader);

impl Configuration {
    pub fn parse(mut data: &[u8], av1c: bool) -> Result<Self, Av1Error> {
        let config = if av1c { Some(read_av1c(data)?) } else { None };
        if let Some(ref c) = config {
            data = c.config_obus;
        }
        let mut header = None;
        while !data.is_empty() {
            let (obu, used) = obu::read(data)?;
            data = &data[used..];
            match obu.kind {
                obu::OBU_SEQUENCE_HEADER if header.is_none() => {
                    let seq = SequenceHeader::parse(obu.payload)?;
                    let color = &seq.color;
                    if seq.profile != 0
                        || color.mono_chrome
                        || !color.subsampling_x
                        || !color.subsampling_y
                        || !matches!(color.bit_depth, 8 | 10)
                    {
                        return Err(Av1Error::Unsupported(
                            "only Main 4:2:0 at 8 or 10 bits is enabled for preview",
                        ));
                    }
                    if let Some(c) = &config
                        && (c.profile != seq.profile
                            || c.bit_depth != color.bit_depth
                            || c.monochrome != color.mono_chrome
                            || c.subsampling_x != color.subsampling_x
                            || c.subsampling_y != color.subsampling_y)
                    {
                        return Err(Av1Error::Corrupt("sequence differs from av1C"));
                    }
                    header = Some(seq);
                }
                obu::OBU_METADATA | obu::OBU_PADDING => {}
                _ => return Err(Av1Error::Corrupt("unexpected configuration OBU")),
            }
        }
        header.map(Self).ok_or(Av1Error::NoSequenceHeader)
    }
}

impl From<Configuration> for Decoder {
    fn from(config: Configuration) -> Self {
        Self {
            seq: Some(config.0),
            ..Self::new()
        }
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
            seen_frame_header: false,
            have_key_frame: false,
        }
    }

    /// A decoder set up from an `av1C` configuration record (Matroska's CodecPrivate, MP4's `av1C` box), whose
    /// OBUs hold the sequence header.
    pub fn from_av1c(record: &[u8]) -> Result<Decoder, Av1Error> {
        let config = read_av1c(record)?;
        let mut d = Decoder::new();
        d.decode(config.config_obus)?;
        Ok(d)
    }

    /// Decodes one temporal unit (OBUs in the low-overhead format, as WebM, MP4 and IVF carry them) and gives the
    /// pictures it shows, in order: usually one, none for a unit of frames not shown yet. A damaged unit gives an
    /// error or damaged pictures, never a panic; decoding can go on from the next unit (cleanly from the next key
    /// frame).
    pub fn decode(&mut self, temporal_unit: &[u8]) -> Result<Vec<Picture>, Av1Error> {
        let mut pictures = Vec::new();
        let mut pos = 0;
        while pos < temporal_unit.len() {
            let (obu, used) = obu::read(&temporal_unit[pos..])?;
            pos += used;
            let mut request = Request {
                capture: Capture::Off,
                render: true,
                cancelled: &mut || false,
                unit: None,
            };
            let mut done = self.obu(&obu, &mut request);
            if let Some(picture) = request.unit.and_then(|u| u.display) {
                pictures.push(picture);
            }
            // (A header that shows a frame again is three bytes, so without this a unit of them would give a
            // picture for every three of its bytes)
            if done.is_ok() && pictures.len() > MOST_SHOWN {
                done = Err(Av1Error::Corrupt(
                    "a temporal unit shows more frames than it can",
                ));
            }
            if let Err(e) = done {
                self.frame = None;
                self.seen_frame_header = false;
                return Err(e);
            }
        }
        Ok(pictures)
    }

    /// Feed exactly one indexed OBU. A header starts a reconstruction, and
    /// only the final tile group (or a redisplay) completes it. The caller
    /// discards the decoder and all pending observations on any error.
    pub fn decode_obu(
        &mut self,
        data: &[u8],
        capture: Capture,
        render: bool,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Option<Unit>, Av1Error> {
        check(cancelled)?;
        let (obu, n) = obu::read(data)?;
        if n != data.len()
            || !matches!(
                obu.kind,
                obu::OBU_FRAME
                    | obu::OBU_FRAME_HEADER
                    | obu::OBU_TILE_GROUP
                    | obu::OBU_REDUNDANT_FRAME_HEADER
            )
        {
            return Err(Av1Error::Corrupt("expected one frame or tile group OBU"));
        }
        let mut req = Request {
            capture,
            render,
            cancelled,
            unit: None,
        };
        self.obu(&obu, &mut req)?;
        Ok(req.unit)
    }

    fn obu(&mut self, o: &obu::Obu, request: &mut Request<'_>) -> Result<(), Av1Error> {
        if let Some(seq) = &self.seq
            && o.kind != obu::OBU_SEQUENCE_HEADER
            && o.kind != obu::OBU_TEMPORAL_DELIMITER
            && seq.operating_point_idc != 0
            && o.has_extension
        {
            let in_temporal = (seq.operating_point_idc >> o.temporal_id) & 1 == 1;
            let in_spatial = (seq.operating_point_idc >> (o.spatial_id + 8)) & 1 == 1;
            if !in_temporal || !in_spatial {
                return Ok(());
            }
        }
        let ids = ObuIds {
            temporal_id: o.temporal_id,
            spatial_id: o.spatial_id,
        };
        match o.kind {
            obu::OBU_SEQUENCE_HEADER => {
                let seq = SequenceHeader::parse(o.payload)?;
                if self.seq.as_ref().is_some_and(|s| {
                    s.color != seq.color || s.use_128x128_superblock != seq.use_128x128_superblock
                }) {
                    // A new coded video sequence: the references no longer fit
                    *self.refs = std::array::from_fn(|_| RefSlot::default());
                    self.have_key_frame = false;
                }
                self.seq = Some(seq);
            }
            obu::OBU_TEMPORAL_DELIMITER => self.seen_frame_header = false,
            obu::OBU_FRAME_HEADER | obu::OBU_REDUNDANT_FRAME_HEADER => {
                if !self.seen_frame_header {
                    self.frame_header(o.payload, &ids, request)?;
                }
            }
            obu::OBU_FRAME => {
                let Some(bits) = self.frame_header(o.payload, &ids, request)? else {
                    return Err(Av1Error::Corrupt("a frame OBU shows an existing frame"));
                };
                let start = bits.div_ceil(8).min(o.payload.len());
                self.tile_group(&o.payload[start..], request)?;
            }
            obu::OBU_TILE_GROUP => self.tile_group(o.payload, request)?,
            // Metadata (HDR, timecodes, ...), padding, the tile lists of large scale tile decoding, and OBU types
            // reserved for later are skipped
            obu::OBU_METADATA | obu::OBU_PADDING | obu::OBU_TILE_LIST => {}
            _ => {}
        }
        Ok(())
    }

    /// Reads a frame header; gives its length in bits when tiles are to follow.
    fn frame_header(
        &mut self,
        data: &[u8],
        ids: &ObuIds,
        request: &mut Request<'_>,
    ) -> Result<Option<usize>, Av1Error> {
        let Some(seq) = &self.seq else {
            return Err(Av1Error::NoSequenceHeader);
        };
        let (h, bits) = match FrameHeader::parse(data, seq, &self.refs, ids) {
            Ok(v) => v,
            Err(Av1Error::Corrupt(_)) if !self.have_key_frame => return Err(Av1Error::NoKeyFrame),
            Err(e) => return Err(e),
        };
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
            self.seen_frame_header = false;
            return Ok(None);
        }
        seq.check_size(h.upscaled_width, h.frame_height)?;
        if h.frame_type == KEY_FRAME {
            self.have_key_frame = true;
        }
        let sb = if seq.use_128x128_superblock { 128 } else { 64 };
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
            usize::from(seq.color.subsampling_x),
            usize::from(seq.color.subsampling_y),
        );
        let cur = FrameBuf::new(
            h.frame_width as usize,
            h.frame_height as usize,
            sb,
            seq.color.num_planes(),
            sx,
            sy,
            seq.color.bit_depth,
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
        for plane in 0..seq.color.num_planes() {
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
        self.seen_frame_header = true;
        Ok(Some(bits))
    }

    fn tile_group(&mut self, data: &[u8], request: &mut Request<'_>) -> Result<(), Av1Error> {
        let Some(seq) = &self.seq else {
            return Err(Av1Error::NoSequenceHeader);
        };
        let Some(f) = self.frame.as_mut() else {
            return Err(Av1Error::Corrupt("tiles came without a frame header"));
        };
        let t = &f.hdr.tile;
        let num_tiles = t.cols * t.rows;
        let mut r = BitReader::new(data);
        let (start, end) = if num_tiles > 1 && r.flag() {
            let bits = t.cols_log2 + t.rows_log2;
            (r.f(bits) as usize, r.f(bits) as usize)
        } else {
            (0, num_tiles - 1)
        };
        r.byte_align();
        if r.overrun() {
            return Err(Av1Error::Truncated);
        }
        if start != f.next_tile || end < start || end >= num_tiles {
            return Err(Av1Error::Corrupt("tile groups are out of order"));
        }
        let mut rest = &data[(r.position() / 8).min(data.len())..];
        for tile_num in start..=end {
            let size = if tile_num == end {
                rest.len()
            } else {
                let n = t.tile_size_bytes as usize;
                if rest.len() < n {
                    return Err(Av1Error::Truncated);
                }
                let mut v = 0usize;
                for (i, &b) in rest[..n].iter().enumerate() {
                    v |= usize::from(b) << (8 * i);
                }
                rest = &rest[n..];
                v.saturating_add(1)
            };
            if size > rest.len() {
                return Err(Av1Error::Truncated);
            }
            let (tile_data, after) = rest.split_at(size);
            rest = after;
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
                seq, &f.hdr, &mut f.st, &self.refs, tile_data, &mut cdf, bounds,
            );
            tile.decode_tile(request.cancelled)?;
            if !tile.sd.valid_end() {
                return Err(Av1Error::Corrupt("invalid tile trailing bits"));
            }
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
            self.seen_frame_header = false;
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
        let sb = if seq.use_128x128_superblock { 128 } else { 64 };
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
            bit_depth: seq.color.bit_depth,
            subsampling: (seq.color.subsampling_x, seq.color.subsampling_y),
            order_hint: h.order_hint,
            saved_order_hints: h.order_hints,
            gm_params: h.gm_params,
            loop_filter_ref_deltas: h.loop_filter_ref_deltas,
            loop_filter_mode_deltas: h.loop_filter_mode_deltas,
            seg: h.seg,
            film_grain: h.film_grain.clone(),
            frame: Some(saved),
        };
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
    let matrix = seq.color.matrix_coefficients;
    let full = seq.color.color_range;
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
        assert_eq!(
            d.decode(&[0x1a, 0x01, 0x10]),
            Err(Av1Error::NoSequenceHeader)
        );
        // Temporal delimiters and padding alone decode to nothing
        assert_eq!(d.decode(&[0x12, 0x00, 0x7a, 0x01, 0x00]), Ok(Vec::new()));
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
