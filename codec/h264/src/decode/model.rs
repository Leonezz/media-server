//! Codec-owned picture, macroblock and optional point observations. Positions
//! are absolute in the coded picture unless explicitly marked as visible.

use std::sync::Arc;

use super::{
    DecodeError::{Invalid, Limit, Unsupported},
    Result, Sample,
};
use crate::{
    picture::Picture,
    slice::{AvcParameterSets, SliceHeader, SliceType},
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

/// A complete type 1 or 5 NAL (no Annex B start code or length prefix).
#[derive(Clone, Copy)]
pub struct Slice<'a> {
    pub nal: &'a [u8],
    pub parameters: &'a AvcParameterSets,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capture {
    /// Retain the macroblock map after the picture has been filtered.
    pub blocks: bool,
    /// Coded luma coordinates inside the visible crop, before display translation.
    pub point: Option<(u32, u32)>,
}

#[derive(Debug)]
pub struct DecodedPicture {
    /// Input identity, independent of presentation order and frame_num wrap.
    pub id: u32,
    pub picture: Picture,
    /// Identities released in presentation order by the decoded picture buffer.
    pub ready: Vec<u32>,
    /// Pending pictures discarded by no_output_of_prior_pics_flag.
    pub discarded: Vec<u32>,
    pub pixels: Arc<Pixels>,
    /// VUI values from the active sequence, not from a different sample description.
    pub video_signal: Option<codec_h26x::VideoSignal>,
    pub slices: Vec<SliceInfo>,
    /// Empty without capture. One joint observation for ordinary coding,
    /// or one per colour_plane_id in component order for separate 4:4:4.
    pub observations: Vec<Observation>,
    /// One flag per 16×32 luma pair in raster order for mixed-grid 4:2:0.
    /// Kept even without the optional analysis map. A field pair uses
    /// alternate chroma rows, a frame pair uses adjacent rows.
    pub field_chroma: Option<Vec<bool>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Observation {
    pub colour_plane_id: Option<u8>,
    /// Raster order, including the coded padding outside the visible window.
    pub blocks: Option<Vec<Macroblock>>,
    pub sample: Option<Sample>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub(super) fn square(x: usize, y: usize, size: usize) -> Self {
        Self {
            x: x as u32,
            y: y as u32,
            width: size as u32,
            height: size as u32,
        }
    }

    pub(super) fn contains(self, (x, y): (u32, u32)) -> bool {
        x >= self.x && y >= self.y && x - self.x < self.width && y - self.y < self.height
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub width: u32,
    pub height: u32,
    pub crop: Rect,
    pub bit_depth: u8,
    pub chroma: ChromaFormatIdc,
    /// In a frame picture, MBAFF changes the traversal and slice address units.
    pub mbaff: bool,
}

impl Geometry {
    pub(super) fn coding(mut self, separate: bool) -> Self {
        if separate {
            self.chroma = ChromaFormatIdc::Monochrome;
        }
        self
    }

    pub(super) fn from_sps(sps: &Sps) -> Result<Self> {
        if let Some(limit) = sps.reconstruction_limit() {
            return Err(Unsupported(limit));
        }
        let chroma = sps
            .get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420);
        const MAX_FS: u64 = 139_264;
        let mb_width = sps.pic_width_in_mbs_minus1.saturating_add(1);
        let mb_height = sps.frame_height_in_mbs();
        // Annex A level 6.2 MaxFS. Bound each dimension too, before allocating
        // even a row of pixels or narrowing to the public coordinate type.
        if mb_width > 1055 || mb_height > 1055 || mb_width * mb_height > MAX_FS {
            return Err(Limit("picture dimensions"));
        }
        // Keep the original 4:2:0 ceiling for reference planes plus the
        // picture under construction. Annex A caps the DPB at 5 * MaxFS
        // macroblocks for level 6.2. Divide before adding a frame to an
        // untrusted max_num_ref_frames.
        const MAX_SAMPLES: u64 = 6 * MAX_FS * (256 + 2 * 64);
        let chroma_samples = chroma.subsampling().map_or(0, |(x, y)| 256 >> (x + y));
        let samples = mb_width * mb_height * (256 + 2 * chroma_samples);
        if sps.max_num_ref_frames >= MAX_SAMPLES / samples {
            return Err(Limit("reference sample storage"));
        }
        let width = sps.get_video_width();
        let height = sps.get_video_height();
        if width == 0 || height == 0 {
            return Err(Invalid("frame crop"));
        }
        let (scale_x, scale_y) = sps.crop_units();
        let (x, y) = sps.frame_cropping.as_ref().map_or((0, 0), |crop| {
            (
                crop.frame_crop_left_offset * scale_x,
                crop.frame_crop_top_offset * scale_y,
            )
        });
        Ok(Self {
            width: mb_width as u32 * 16,
            height: mb_height as u32 * 16,
            crop: Rect {
                x: x as u32,
                y: y as u32,
                width: width as u32,
                height: height as u32,
            },
            bit_depth: 8 + sps.get_bit_depth_luma_minus8().unwrap_or(0) as u8,
            chroma,
            mbaff: sps.mb_adaptive_frame_field_flag == Some(true) && !sps.frame_mbs_only(),
        })
    }

    pub(super) fn grid(self, component: usize) -> Grid {
        let (x, y) = if component == 0 {
            (0, 0)
        } else {
            self.chroma.subsampling().unwrap_or((0, 0))
        };
        Grid { x, y }
    }

    pub(super) fn common_444(self) -> bool {
        self.chroma == ChromaFormatIdc::Chroma444
    }

    pub(super) fn precision(self) -> Precision {
        Precision {
            extra_bits: self.bit_depth - 8,
        }
    }

    pub fn plane_count(self) -> usize {
        if self.chroma == ChromaFormatIdc::Monochrome {
            1
        } else {
            3
        }
    }

    /// Locate a coded luma sample in the retained raster map. A field
    /// pair alternates members on successive display lines (§6.4.1).
    pub fn macroblock_at(self, blocks: &[Macroblock], (x, y): (u32, u32)) -> Option<&Macroblock> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let slot = |row: u32| {
            blocks.get(
                (row as usize)
                    .checked_mul(self.stride())?
                    .checked_add(x as usize / 16)?,
            )
        };
        let mb = slot(y / 16)?;
        if mb.field_coded {
            slot(y / 32 * 2 + y % 2)
        } else {
            Some(mb)
        }
    }

    pub(super) fn field_chroma(self, blocks: &[Macroblock]) -> Option<Vec<bool>> {
        if self.chroma != ChromaFormatIdc::Chroma420 || !blocks.iter().any(|mb| mb.field_coded) {
            return None;
        }
        let width = self.stride();
        Some(
            blocks
                .chunks_exact(width * 2)
                .flat_map(|pair| pair[..width].iter().map(|mb| mb.field_coded))
                .collect(),
        )
    }

    pub(super) fn stride(self) -> usize {
        self.width as usize / 16
    }

    pub(super) fn count(self) -> usize {
        self.stride() * (self.height as usize / 16)
    }

    /// §6.4.1. Storage and co-located motion are always in raster order.
    /// The input is a checked CurrMbAddr, in bitstream order.
    pub(super) fn raster_index(self, address: usize) -> usize {
        if !self.mbaff {
            return address;
        }
        let pair = address / 2;
        let width = self.stride();
        (2 * (pair / width) + address % 2) * width + pair % width
    }

    /// A separate field has its own CurrMbAddr space. The retained map
    /// interleaves its macroblock rows with those of the other field.
    pub(super) fn raster(self, address: usize, field: Option<crate::picture::Parity>) -> usize {
        match field {
            Some(parity) => {
                let stride = self.stride();
                (2 * (address / stride) + parity as usize) * stride + address % stride
            }
            None => self.raster_index(address),
        }
    }

    pub(super) fn origin(self, address: usize, field: bool) -> [usize; 2] {
        [
            16 * (address % self.stride()),
            16 * ((address / self.stride()) >> u8::from(field)),
        ]
    }
}

/// Mapping between an AVC coding grid and its display lines. Apply this
/// after chroma subsampling, independently on every component plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rows {
    #[default]
    Frame,
    Top,
    Bottom,
}

impl From<crate::picture::Parity> for Rows {
    fn from(p: crate::picture::Parity) -> Self {
        match p {
            crate::picture::Parity::Top => Self::Top,
            crate::picture::Parity::Bottom => Self::Bottom,
        }
    }
}

impl crate::picture::SliceReferences {
    /// Map the bitstream ref_idx to the active list. Only an MBAFF
    /// field macroblock expands each frame slot to two indices.
    pub fn slot(&self, rows: Rows, index: u8) -> u8 {
        if self.field().is_some() {
            index
        } else {
            rows.slot(index)
        }
    }

    pub fn target_rows(&self, rows: Rows, list: usize, index: u8) -> Rows {
        self.target_field(list, usize::from(index))
            .map_or_else(|| rows.reference(index), Rows::from)
    }
}

impl Rows {
    pub(super) fn new(field: bool, row: usize) -> Self {
        match (field, row % 2) {
            (false, _) => Self::Frame,
            (true, 0) => Self::Top,
            _ => Self::Bottom,
        }
    }

    pub fn field(self) -> bool {
        self != Self::Frame
    }

    pub fn slot(self, index: u8) -> u8 {
        index >> u8::from(self.field())
    }

    /// §8.2.4.2.5. List entries alternate same and opposite parity.
    pub fn reference(self, index: u8) -> Self {
        match (self, index % 2) {
            (Self::Top, 1) => Self::Bottom,
            (Self::Bottom, 1) => Self::Top,
            _ => self,
        }
    }

    pub(super) fn select(self, frame: i64, fields: [i64; 2]) -> i64 {
        match self {
            Self::Frame => frame,
            Self::Top => fields[0],
            Self::Bottom => fields[1],
        }
    }

    pub(super) fn chroma_adjustment(self, target: Self) -> i32 {
        match (self, target) {
            (Self::Top, Self::Bottom) => -2,
            (Self::Bottom, Self::Top) => 2,
            _ => 0,
        }
    }

    pub fn physical(self, y: usize) -> usize {
        match self {
            Self::Frame => y,
            Self::Top => 2 * y,
            Self::Bottom => 2 * y + 1,
        }
    }
}

/// Per-component sampling in a macroblock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Grid {
    pub x: u8,
    pub y: u8,
}

impl Grid {
    pub fn subsampled(self) -> bool {
        self.x != 0 || self.y != 0
    }

    pub fn width(self) -> usize {
        16 >> self.x
    }
    pub fn height(self) -> usize {
        16 >> self.y
    }

    pub fn component(self, rect: Rect) -> Rect {
        Rect {
            x: rect.x >> self.x,
            y: rect.y >> self.y,
            width: rect.width >> self.x,
            height: rect.height >> self.y,
        }
    }
}

/// Extra sample bits from the checked SPS. QP used in syntax and
/// deblocking is signed. Only inverse scaling and bypass use QP prime.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Precision {
    pub extra_bits: u8,
}

impl Precision {
    pub fn max(self) -> i32 {
        (256 << self.extra_bits) - 1
    }

    pub fn midpoint(self) -> i32 {
        128 << self.extra_bits
    }

    pub fn qp_offset(self) -> i8 {
        6 * self.extra_bits as i8
    }

    pub fn update_qp(self, previous: i8, delta: i8) -> i8 {
        // Equation 7-39. At 14 bits the pre-wrap sum can reach 130,
        // although the resulting signed QP is always in -36..=51.
        let offset = i16::from(self.qp_offset());
        let shifted = i16::from(previous) + i16::from(delta) + offset;
        (shifted.rem_euclid(52 + offset) - offset) as i8
    }

    pub fn check_level(self, level: i32) -> Result<i32> {
        let bound = 1 << (15 + self.extra_bits);
        if (-bound..bound).contains(&level) {
            Ok(level)
        } else {
            Err(Invalid("transform coefficient range"))
        }
    }
}

/// Native Y, Cb and Cr, with no chroma synthesis for monochrome sequences.
#[derive(Debug, PartialEq, Eq)]
pub struct Pixels {
    pub geometry: Geometry,
    pub planes: Vec<Plane>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub crop: Rect,
    pub samples: Vec<u16>,
    pub(super) precision: Precision,
}

impl Plane {
    pub fn visible_rows(&self) -> impl ExactSizeIterator<Item = &[u16]> {
        let x = self.crop.x as usize;
        let end = x + self.crop.width as usize;
        self.samples
            .chunks_exact(self.width)
            .skip(self.crop.y as usize)
            .take(self.crop.height as usize)
            .map(move |r| &r[x..end])
    }

    pub(super) fn at(&self, x: usize, y: usize) -> u16 {
        self.samples[y * self.width + x]
    }

    pub(super) fn region(&self, rect: Rect, rows: Rows) -> Vec<u16> {
        let mut out = Vec::with_capacity((rect.width * rect.height) as usize);
        for y in rect.y..rect.y + rect.height {
            let start = rows.physical(y as usize) * self.width + rect.x as usize;
            out.extend_from_slice(&self.samples[start..start + rect.width as usize]);
        }
        out
    }
}

impl Pixels {
    pub(super) fn new(geometry: Geometry) -> Self {
        let planes = (0..geometry.plane_count())
            .map(|component| {
                let grid = geometry.grid(component);
                let width = (geometry.width as usize) >> grid.x;
                let height = (geometry.height as usize) >> grid.y;
                Plane {
                    width,
                    height,
                    precision: geometry.precision(),
                    samples: vec![0; width * height],
                    crop: grid.component(geometry.crop),
                }
            })
            .collect();
        Self { geometry, planes }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SliceInfo {
    pub kind: SliceType,
    pub colour_plane_id: Option<u8>,
    pub cabac: bool,
    /// First CurrMbAddr. The raw first_mb_in_slice counts pairs for MBAFF.
    pub first_mb: u32,
    /// Inferred from first_mb when the PPS enables flexible ordering.
    pub slice_group: Option<u8>,
    /// Actual count in this slice. Addresses need not be contiguous.
    pub macroblocks: u32,
    pub initial_qp: i8,
    /// Some encoders set spare low bits at a CABAC flush before I_PCM
    /// or at the end of a slice.
    /// They carry no bins. Retain this nonconformance without dropping
    /// otherwise complete pictures.
    pub nonzero_cabac_alignment: bool,
    pub filter: Filter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filter {
    pub disable_idc: u8,
    pub alpha_c0: i8,
    pub beta: i8,
}

impl From<&SliceHeader> for Filter {
    fn from(h: &SliceHeader) -> Self {
        Self {
            disable_idc: h.disable_deblocking_filter_idc.unwrap_or(0),
            alpha_c0: 2 * h.slice_alpha_c0_offset_div2.unwrap_or(0) as i8,
            beta: 2 * h.slice_beta_offset_div2.unwrap_or(0) as i8,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    IntraNxN,
    Intra16(u8),
    Pcm,
    Inter,
    Direct,
    Skip,
}

impl Mode {
    pub fn intra(self) -> bool {
        matches!(self, Self::IntraNxN | Self::Intra16(_) | Self::Pcm)
    }
}

/// All sub-block arrays are in raster order, including the CAVLC 8×8
/// sub-lists. DC belongs to the whole component, independently of AC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Macroblock {
    /// CurrMbAddr, also used by the indexed syntax tree.
    pub address: u32,
    /// A field pair occupies alternate sample lines in each component.
    /// For MBAFF, even addresses own the top field, odd ones the bottom.
    pub field_coded: bool,
    /// Independent coded fields retain their own macroblock addresses.
    pub field_picture: Option<crate::picture::Parity>,
    pub slice_index: u32,
    pub mode: Mode,
    /// Absent for skips. Raw syntax is kept separate from the effective mode.
    pub mb_type: Option<u8>,
    pub sub_mb_type: Option<[u8; 4]>,
    pub qp: [i8; 3],
    pub pattern: u8,
    pub transform_8x8: Option<bool>,
    pub intra_modes: [u8; 16],
    pub chroma_mode: Option<u8>,
    /// Per component, indexed on its own 4×4 grid. For 8×8 CAVLC
    /// each cell carries one interleaved list, not a spatial count.
    pub nonzero: [[u8; 16]; 3],
    pub dc: [u8; 3],
    pub cells: [Cell; 16],
}

impl Macroblock {
    pub fn rows(&self) -> Rows {
        self.field_picture.map_or_else(
            || Rows::new(self.field_coded, self.address as usize),
            Rows::from,
        )
    }

    pub(super) fn new(slice_index: u32, address: u32) -> Self {
        Self {
            address,
            field_coded: false,
            field_picture: None,
            slice_index,
            mode: Mode::Skip,
            mb_type: None,
            sub_mb_type: None,
            qp: [0; 3],
            pattern: 0,
            transform_8x8: None,
            intra_modes: [2; 16],
            chroma_mode: None,
            nonzero: [[0; 16]; 3],
            dc: [0; 3],
            cells: [Cell::default(); 16],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    pub direct: bool,
    pub motion: [Option<Motion>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Motion {
    pub index: u8,
    /// Explicit reference-list parity for an independent field slice.
    pub field_target: Option<crate::picture::Parity>,
    /// True only if a ref_idx syntax element selected this slot.
    pub index_coded: bool,
    /// Quarter-luma-sample units.
    pub vector: [i16; 2],
    /// None for skip and direct even when their displacement is nonzero.
    pub difference: Option<[i16; 2]>,
}

impl Motion {
    pub fn slot(self, source: Rows) -> u8 {
        if self.field_target.is_some() {
            self.index
        } else {
            source.slot(self.index)
        }
    }
    pub fn target(self, source: Rows) -> Rows {
        self.field_target
            .map_or_else(|| source.reference(self.index), Rows::from)
    }
}
