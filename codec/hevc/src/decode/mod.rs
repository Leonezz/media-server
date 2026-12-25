//! Native base-layer HEVC reconstruction (ITU-T H.265 §§7–9).
//!
//! The caller supplies individual VCL NAL units with the parameter-set
//! snapshot active at each unit. Framing and scheduling belong to the caller.

mod cabac;
mod coding;
mod filter;
mod frame;
mod hash;
mod inter;
mod interpolation;
mod intra;
mod palette;
mod residual;
mod stream;
pub mod trace;
mod transform;

use std::sync::Arc;

use crate::{
    errors::HevcCodecError,
    nalu::HevcNaluType,
    picture::{Picture, PictureTracker, ReferenceTarget, SliceReferences},
    slice::{HevcParameterSets, SliceCoding, SlicePps, SliceSps},
};
use tokio_util::bytes::Bytes;
use wire_codec::{BitPos, InspectFocus, SyntaxTree};
use yams_diagnostics::{Diagnostic, Reason, reason};

use cabac::{Cabac, Input, Models, Registers, Syntax};
pub use frame::{BlockMap, Cell, Ctu, Image, Mode, Motion, Rect, Sao, SaoMerge};
use frame::{Collocated, Stored};
use trace::{Origin, Watch};

#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("HEVC parameter or slice header")]
    Header(#[from] HevcCodecError),
    #[error("HEVC slice data")]
    Data(#[from] wire_codec::WireCodecError),
    #[error("HEVC picture does not support {0}")]
    Unsupported(&'static str),
    #[error("invalid HEVC {0}")]
    Invalid(&'static str),
    #[error("decoded picture hash has {actual} components, expected {expected}")]
    HashComponents { expected: usize, actual: usize },
    #[error("Missing CTU at raster address {0} (incomplete picture)")]
    MissingCtu(u32),
    #[error("HEVC picture missing reference in segment {segment}, L{list}[{index}]")]
    MissingReference {
        segment: usize,
        list: usize,
        index: usize,
    },
    #[error("HEVC decoder {0} limit exceeded")]
    Limit(&'static str),
    #[error("HEVC segment {segment}, CTU {ctu}, NAL position {position}")]
    Segment {
        segment: usize,
        ctu: usize,
        position: BitPos,
        #[source]
        source: Box<DecodeError>,
    },
    #[error("HEVC decoding cancelled")]
    Cancelled,
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Header(ref source) => return source.diagnostic(),
            Self::Data(ref source) => return source.diagnostic(),
            Self::Unsupported(_) => reason!("hevc.unsupported"),
            Self::Invalid(_) => reason!("hevc.invalid_data"),
            Self::HashComponents { expected, actual } => {
                reason!("hevc.hash_components", expected, actual)
            }
            Self::MissingCtu(address) => reason!("hevc.missing_ctu", address),
            Self::MissingReference {
                segment,
                list,
                index,
            } => {
                reason!("hevc.missing_reference", segment, list, index)
            }
            Self::Limit(_) => reason!("hevc.limit"),
            Self::Segment {
                segment,
                ctu,
                position,
                ref source,
            } => source
                .diagnostic()?
                .field("segment", segment)
                .field("ctu", ctu)
                .field("nal_bit", position.to_wire_bits()),
            Self::Cancelled => reason!("hevc.cancelled"),
        })
    }
}

// Bound storage independently of the advertised level. The sample budget
// is the Level 6.2 envelope (Annex A, Table A.8 and equation A-2).
const MAX_LUMA_SAMPLES: usize = 35_651_584;

type Result<T> = std::result::Result<T, DecodeError>;

pub struct Segment<'a> {
    /// One complete VCL NAL, including its two header bytes, without framing.
    pub nal: Bytes,
    /// The snapshot at this NAL boundary, before consuming any later NAL.
    pub sets: &'a HevcParameterSets,
}

pub struct AccessUnit<'a> {
    pub id: u32,
    pub segments: &'a [Segment<'a>],
}

/// Inspect a VCL segment during the same traversal used to reconstruct it.
/// The focus, symbols, diagnostics and escape positions all use complete NAL
/// coordinates (including the two header bytes, excluding transport framing).
pub struct Inspection<'a> {
    pub segment: usize,
    pub focus: Option<InspectFocus>,
    pub receive: &'a mut dyn FnMut(SyntaxTree),
}

#[derive(Default)]
pub struct Capture<'a> {
    pub blocks: bool,
    pub watch: Option<Watch<'a>>,
    pub inspect: Option<Inspection<'a>>,
}

#[derive(Debug)]
pub struct DecodedPicture {
    pub picture: Picture,
    pub image: Arc<Image>,
    pub blocks: Option<BlockMap>,
    pub output: bool,
    pub origin: Option<Origin>,
    /// A random-access CRA loses the high bits of the continuous POC.
    /// A caller with a continuous picture index may restore only a whole
    /// multiple of this period. IDR and BLA pictures have no ambiguity.
    pub cold_cra_period: Option<i64>,
}

/// Clones share immutable reference planes and collocated motion fields.
/// Each clone advances its own picture tracker and reference membership.
#[derive(Clone, Default)]
pub struct Decoder {
    history: PictureTracker,
    references: Vec<Arc<Stored>>,
}

/// Prediction references distinguish the current pre-filter picture
/// from complete, immutable DPB surfaces. The current picture is marked
/// long term only while this picture is being decoded (§8.1.2).
#[derive(Clone, Copy)]
enum PredictionRef<'a> {
    Current {
        id: u32,
        poc: i64,
    },
    Stored {
        picture: &'a Stored,
        long_term: bool,
    },
}

impl PredictionRef<'_> {
    fn id(self) -> u32 {
        match self {
            Self::Current { id, .. } => id,
            Self::Stored { picture, .. } => picture.id,
        }
    }

    fn poc(self) -> i64 {
        match self {
            Self::Current { poc, .. } => poc,
            Self::Stored { picture, .. } => picture.poc,
        }
    }

    fn long_term(self) -> bool {
        match self {
            Self::Current { .. } => true,
            Self::Stored { long_term, .. } => long_term,
        }
    }

    fn image<'a>(&'a self, current: &'a Image) -> &'a Image {
        match self {
            Self::Current { .. } => current,
            Self::Stored { picture, .. } => &picture.image,
        }
    }
}

struct Frame<'a, 'b> {
    id: u32,
    sps: &'a SliceSps,
    pps: &'a SlicePps,
    picture: &'a Picture,
    coding: &'a SliceCoding,
    references: &'a [Arc<Stored>],
    image: Image,
    map: BlockMap,
    order: Vec<usize>,
    next: usize,
    addr: usize,
    independent: usize,
    segment: usize,
    substream: usize,
    offset: u32,
    qp: coding::Qp,
    watch: Option<Watch<'b>>,
    origin: Option<Origin>,
    cancelled: &'a mut dyn FnMut() -> bool,
}

impl<'a> Frame<'a, '_> {
    fn check(&mut self) -> Result<()> {
        if (self.cancelled)() {
            return Err(DecodeError::Cancelled);
        }
        Ok(())
    }

    fn slice(&self) -> &SliceReferences {
        &self.picture.slices[self.segment]
    }

    fn available(&self, x: isize, y: isize) -> Option<&Cell> {
        let (ctu, cell) = self.map.at(x as usize, y as usize)?;
        (ctu.independent == self.independent
            && ctu.tile == self.map.ctus[self.addr].tile
            && cell.cu_log2 != 0)
            .then_some(cell)
    }

    fn current(&self, list: usize, index: usize) -> bool {
        self.pps.screen.current && self.slice().lists[list].get(index) == Some(&Some(self.id))
    }

    fn reference(&self, segment: usize, list: usize, index: usize) -> Result<PredictionRef<'a>> {
        let missing = || DecodeError::MissingReference {
            segment,
            list,
            index,
        };
        let id = self.picture.slices[segment].lists[list]
            .get(index)
            .copied()
            .flatten()
            .ok_or_else(missing)?;
        if self.pps.screen.current && id == self.id {
            return Ok(PredictionRef::Current {
                id,
                poc: self.picture.poc,
            });
        }
        let r = self
            .references
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(missing)?;
        let long = self
            .picture
            .rps
            .iter()
            .any(|v| v.id == Some(id) && !matches!(v.target, ReferenceTarget::ShortTerm(_)));
        Ok(PredictionRef::Stored {
            picture: r,
            long_term: long,
        })
    }

    fn collocated_motion(&mut self) -> Result<Vec<[Option<Collocated>; 2]>> {
        let mut output =
            Vec::with_capacity(self.image.width.div_ceil(16) * self.image.height.div_ceil(16));
        for y in (0..self.image.height).step_by(16) {
            self.check()?;
            for x in (0..self.image.width).step_by(16) {
                let mut pair = [None; 2];
                let cell = self.map.cell(x, y);
                let segment = self.map.ctus[self.map.address(x, y)].segment;
                for (list, item) in pair.iter_mut().enumerate() {
                    if let Some(motion) = cell.motion[list] {
                        let r = self.reference(segment, list, usize::from(motion.index))?;
                        *item = Some(Collocated {
                            motion,
                            poc: r.poc(),
                            long_term: r.long_term(),
                        });
                    }
                }
                output.push(pair);
            }
        }
        Ok(output)
    }
}

impl Decoder {
    /// Decode one access unit in decoding order. An omitted RASL after
    /// random access yields Ok(None) and never enters the reference buffer.
    /// On failure or cancellation all previously committed state is intact.
    pub fn decode(
        &mut self,
        unit: AccessUnit<'_>,
        mut capture: Capture<'_>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<DecodedPicture>> {
        if unit.segments.is_empty() {
            return Err(DecodeError::Invalid("empty access unit"));
        }
        if unit.segments.len() > 32768 {
            return Err(DecodeError::Limit("slice segment count"));
        }
        let mut parsed = Vec::with_capacity(unit.segments.len());
        let mut bytes = 0usize;
        let mut subsets = 0usize;
        for segment in unit.segments {
            if cancelled() {
                return Err(DecodeError::Cancelled);
            }
            bytes = bytes
                .checked_add(segment.nal.len())
                .filter(|&v| v <= 256 << 20)
                .ok_or(DecodeError::Limit("access unit size"))?;
            let header = segment.sets.slice_and_data(&segment.nal)?;
            // Every subset must own at least one CTU (minimum 16×16).
            subsets += 1 + header.0.entry_sizes.len();
            if subsets > MAX_LUMA_SAMPLES / 256 {
                return Err(DecodeError::Limit("entropy substream count"));
            }
            parsed.push(header);
        }
        let first = &parsed[0].0;
        let sps = &*first.sps;
        let pps = &*first.pps;
        let mut history = self.history.clone();
        let picture = history.push(unit.id, parsed.iter().map(|(s, _)| Ok(s.clone())))?;
        if picture.skipped_rasl {
            self.history = history;
            return Ok(None);
        }
        if !picture.reset && self.references.iter().any(|r| r.id == unit.id) {
            return Err(DecodeError::Invalid("duplicate reference identity"));
        }
        for (segment, slice) in picture.slices.iter().enumerate() {
            for (list, refs) in slice.lists.iter().enumerate() {
                for (index, id) in refs.iter().enumerate() {
                    if pps.screen.current && *id == Some(unit.id) {
                        continue;
                    }
                    if id.is_none_or(|id| !self.references.iter().any(|r| r.id == id)) {
                        return Err(DecodeError::MissingReference {
                            segment,
                            list,
                            index,
                        });
                    }
                }
            }
        }
        if let Some(tool) = crate::slice::reconstruction_limit(first.base_layer, sps, pps) {
            return Err(DecodeError::Unsupported(tool));
        }
        let coding = first
            .coding
            .as_ref()
            .ok_or(DecodeError::Invalid("first slice header"))?;
        let max_depth = sps.ctb_log2 - sps.min_cb_log2;
        if pps.cu_qp_delta_depth.is_some_and(|d| d > max_depth)
            || pps.chroma_depth > max_depth
            || pps.log2_parallel_merge_level_minus2 + 2 > sps.ctb_log2
            || pps
                .sao_scale
                .iter()
                .any(|&v| v > sps.sps.bit_depth_luma.get().saturating_sub(10))
        {
            return Err(DecodeError::Invalid("PPS coding tools for active SPS"));
        }
        if capture
            .inspect
            .as_ref()
            .is_some_and(|i| i.segment >= parsed.len())
        {
            return Err(DecodeError::Invalid("inspection segment index"));
        }
        let image = Image::new(sps, history.retained_references().count())?;
        if capture
            .watch
            .as_ref()
            .is_some_and(|w| w.point.0 >= image.width || w.point.1 >= image.height)
        {
            return Err(DecodeError::Invalid("observation point"));
        }
        let (map, order) = BlockMap::new(&image, sps, pps)?;
        let mut frame = Frame {
            id: unit.id,
            sps,
            pps,
            coding,
            picture: &picture,
            references: &self.references,
            image,
            map,
            order,
            next: 0,
            addr: 0,
            independent: 0,
            segment: 0,
            substream: 0,
            offset: 0,
            qp: Default::default(),
            watch: capture.watch,
            origin: None,
            cancelled: &mut cancelled,
        };
        frame.decode_segments(unit.segments, &parsed, &mut capture.inspect)?;
        frame.apply_filters()?;
        let retain = history.retained_references().any(|(id, _)| id == unit.id);
        let motion = if retain {
            frame.collocated_motion()?
        } else {
            Vec::new()
        };
        frame.check()?;
        let Frame {
            image, map, origin, ..
        } = frame;
        let image = Arc::new(image);
        self.references
            .retain(|r| r.id != unit.id && history.retained_references().any(|(id, _)| id == r.id));
        if retain {
            self.references.push(Arc::new(Stored {
                id: unit.id,
                poc: picture.poc,
                image: Arc::clone(&image),
                motion,
            }));
        }
        self.history = history;
        Ok(Some(DecodedPicture {
            cold_cra_period: (picture.reset && first.nal_type == HevcNaluType::CraNut)
                .then_some(1i64 << sps.poc_lsb_bits),
            picture,
            image,
            blocks: capture.blocks.then_some(map),
            output: coding.output,
            origin,
        }))
    }
}
