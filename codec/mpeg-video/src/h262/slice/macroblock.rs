//! Macroblock addressing, modes and the conditional residual layout.
use super::{MotionMode, NonScalable, Vectors, scale, tables};
use crate::{
    VideoResult,
    error::{invalid, unsupported},
    h262::{
        block::{Block, Coding, Component, IntraVlc},
        codes::{ChromaFormat, PictureStructure, PictureType},
    },
    start,
};
use std::{borrow::Cow, num::NonZeroU8};
use wire_codec::BitInspectWith;
use wire_codec::{BitCursor, InspectLabel, MsbLookahead, WireSchema};

/// Each variant describes one allowed tuple of prediction, pattern
/// and quantiser flags from Tables B.2–B.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum MacroblockType {
    Intra,
    IntraQuant,
    PatternOnly,
    PatternQuant,
    Forward,
    ForwardPattern,
    ForwardQuant,
    Backward,
    BackwardPattern,
    BackwardQuant,
    Interpolated,
    InterpolatedPattern,
    InterpolatedQuant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prediction {
    Intra,
    ZeroMotion,
    Forward,
    Backward,
    Bidirectional,
}

impl MacroblockType {
    pub fn prediction(self) -> Prediction {
        use MacroblockType::*;
        match self {
            Intra | IntraQuant => Prediction::Intra,
            PatternOnly | PatternQuant => Prediction::ZeroMotion,
            Forward | ForwardPattern | ForwardQuant => Prediction::Forward,
            Backward | BackwardPattern | BackwardQuant => Prediction::Backward,
            Interpolated | InterpolatedPattern | InterpolatedQuant => Prediction::Bidirectional,
        }
    }

    fn changes_scale(self) -> bool {
        use MacroblockType::*;
        matches!(
            self,
            IntraQuant | PatternQuant | ForwardQuant | BackwardQuant | InterpolatedQuant
        )
    }

    fn has_pattern(self) -> bool {
        use MacroblockType::*;
        !matches!(self, Intra | IntraQuant | Forward | Backward | Interpolated)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum AddressCode {
    Increment(u8),
    Escape,
}

impl InspectLabel for AddressCode {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(match self {
            Self::Increment(n) => n.to_string().into(),
            Self::Escape => "macroblock_escape".into(),
        })
    }
}

/// First six coded block flags, in transmission order (Table B.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pattern(pub(super) u8);

impl InspectLabel for Pattern {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(format!("cbp {:06b}", self.0).into())
    }
}

const BASE: u8 = 6;
const EXTRA_422: u8 = 2;
const EXTRA_444: u8 = 6;
const LUMA: u8 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012, syntax="6.2.5.3",semantics="6.3.17.4")]
pub struct Patterns {
    /// Table B.9 codeword for blocks 0–5.
    #[wire(binary)]
    coded_block_pattern_420: Pattern,
    /// Flags for blocks 6–7 in 4:2:2.
    #[wire(binary)]
    coded_block_pattern_1: Option<u8>,
    /// Flags for blocks 6–11 in 4:4:4.
    #[wire(binary)]
    coded_block_pattern_2: Option<u8>,
}

impl Patterns {
    fn read(b: &mut impl BitCursor, chroma: ChromaFormat) -> VideoResult<Self> {
        let f = Self::F;
        let base = b.vlc(f.coded_block_pattern_420, &tables::PATTERN)?;
        let (ext1, ext2) = match chroma {
            ChromaFormat::Yuv420 => {
                if base.0 == 0 {
                    return Err(b.field_error(
                        f.coded_block_pattern_420,
                        invalid("coded_block_pattern_420", 0u8),
                    ));
                }
                (None, None)
            }
            ChromaFormat::Yuv422 => (
                Some(b.u8_bits(f.coded_block_pattern_1, EXTRA_422.into())?),
                None,
            ),
            ChromaFormat::Yuv444 => (
                None,
                Some(b.u8_bits(f.coded_block_pattern_2, EXTRA_444.into())?),
            ),
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
        };
        Ok(Self {
            coded_block_pattern_420: base,
            coded_block_pattern_1: ext1,
            coded_block_pattern_2: ext2,
        })
    }

    pub fn coded(self, index: u8) -> bool {
        if index < BASE {
            return self.coded_block_pattern_420.0 & (1 << (BASE - 1 - index)) != 0;
        }
        let (value, width) = if let Some(v) = self.coded_block_pattern_1 {
            (v, EXTRA_422)
        } else if let Some(v) = self.coded_block_pattern_2 {
            (v, EXTRA_444)
        } else {
            return false;
        };
        index < BASE + width && value & (1 << (BASE + width - 1 - index)) != 0
    }
}

/// The address increment includes all escape words. The column is
/// zero-based and includes the previous coded macroblock's position.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::H262_2012, syntax="6.2.5",semantics="6.3.17")]
#[wire_transient(
    macroblock_escape,
    doc = "Each fixed escape increases the following increment by 33."
)]
#[wire_transient(marker_bit, doc = "Fixed one after concealment vectors.")]
#[wire_scope(motion_vectors, doc = "Forward or backward prediction vectors.")]
#[wire_scope(coded_block_pattern, doc = "Select which residual blocks are present.")]
#[wire_scope(block, doc = "One coded block at its original colour block index.")]
pub struct Macroblock {
    /// Final VLC of the increment, with the complete value retained.
    #[wire(binary)]
    macroblock_address_increment: u16,
    #[wire(skip)]
    column: u16,
    /// Prediction, quantiser and residual presence (Tables B.2–B.4).
    #[wire(binary)]
    pub macroblock_type: MacroblockType,
    #[wire(skip)]
    pub motion_mode: Option<MotionMode>,
    /// Field DCT when set. Omitted for frame-only prediction and field pictures.
    pub dct_type: Option<bool>,
    /// A new non-zero quantiser scale index for this and following macroblocks.
    pub quantiser_scale_code: Option<NonZeroU8>,
    #[wire(skip)]
    pub forward: Option<Vectors>,
    #[wire(skip)]
    pub backward: Option<Vectors>,
    #[wire(skip)]
    pattern: Option<Patterns>,
    #[wire(skip)]
    blocks: Vec<Block>,
}

impl Macroblock {
    pub fn column(&self) -> u16 {
        self.column
    }

    pub fn increment(&self) -> u16 {
        self.macroblock_address_increment
    }

    pub fn pattern(&self) -> Option<Patterns> {
        self.pattern
    }

    /// Includes only coded blocks. Positions in the output are the
    /// original indices from Tables 6-20 and Figures 6-10–6-12.
    pub fn blocks(&self) -> impl Iterator<Item = (u8, &Block)> {
        (0..BASE + EXTRA_444)
            .filter(|&i| self.pattern.is_none_or(|p| p.coded(i)))
            .zip(&self.blocks)
    }

    fn address(
        b: &mut impl MsbLookahead,
        ctx: NonScalable<'_>,
        previous: Option<&Self>,
        intra_only: bool,
    ) -> VideoResult<(u16, u16)> {
        let f = Self::F;
        let first = previous.map_or(0, |prev| prev.column + 1);
        // At slice start the increment selects a column, not skipped
        // macroblocks. Within the slice enforce §6.3.17 immediately.
        let contiguous = previous.is_some_and(|prev| {
            intra_only
                || ctx.kind == PictureType::Intra
                || (ctx.kind == PictureType::Bidirectional
                    && prev.macroblock_type.prediction() == Prediction::Intra)
        });
        let limit = if contiguous {
            (ctx.columns() - first).min(1)
        } else {
            ctx.columns() - first
        };
        let mut escaped = 0;
        let increment = loop {
            let field = if b.has_bits(tables::ESCAPE_PREFIX_BITS as usize)
                && b.peek_bits(tables::ESCAPE_PREFIX_BITS)? == 0
            {
                f.macroblock_escape
            } else {
                f.macroblock_address_increment
            };
            match b.vlc(field, &tables::ADDRESS)? {
                AddressCode::Increment(n) => break escaped + u16::from(n),
                AddressCode::Escape => {
                    escaped += tables::ESCAPE_INCREMENT;
                    if escaped >= limit {
                        return Err(b.field_error(
                            field,
                            invalid("macroblock_address_increment", escaped + 1),
                        ));
                    }
                }
            }
        };
        if increment > limit {
            return Err(b.field_error(
                f.macroblock_address_increment,
                invalid("macroblock_address_increment", increment),
            ));
        }
        Ok((increment, first + increment - 1))
    }

    pub(super) fn read(
        b: &mut impl MsbLookahead,
        ctx: NonScalable<'_>,
        previous: Option<&Self>,
        intra_only: bool,
    ) -> VideoResult<Self> {
        let f = Self::F;
        let (macroblock_address_increment, column) = Self::address(b, ctx, previous, intra_only)?;
        let kind = match ctx.kind {
            PictureType::Intra => b.vlc(f.macroblock_type, &tables::INTRA)?,
            PictureType::Predictive => b.vlc(f.macroblock_type, &tables::PREDICTIVE)?,
            PictureType::Bidirectional => b.vlc(f.macroblock_type, &tables::BIDIRECTIONAL)?,
            PictureType::Reserved(v) => return Err(unsupported("picture_coding_type", v)),
        };
        let prediction = kind.prediction();
        let intra = prediction == Prediction::Intra;
        if intra_only && !intra {
            return Err(b.field_error(f.macroblock_type, invalid("macroblock_intra", 0u8)));
        }
        let has_forward = matches!(prediction, Prediction::Forward | Prediction::Bidirectional);
        let has_backward = matches!(prediction, Prediction::Backward | Prediction::Bidirectional);
        let conceal = intra && ctx.coding.concealment_motion_vectors;
        let frame_select = ctx.coding.picture_structure == PictureStructure::Frame
            && !ctx.coding.frame_pred_frame_dct;
        let signalled = (has_forward || has_backward) && !ctx.coding.frame_pred_frame_dct;
        let (motion_mode, shape) = MotionMode::read(b, ctx, signalled)?;
        let dct_type = if frame_select && (intra || kind.has_pattern()) {
            Some(b.bit(f.dct_type)?)
        } else {
            None
        };
        let quantiser_scale_code = if kind.changes_scale() {
            Some(scale(b, f.quantiser_scale_code)?)
        } else {
            None
        };
        let mut vectors = |direction: usize| {
            b.scope_indexed(f.motion_vectors, direction as u32, |b| {
                Vectors::read(b, ctx.coding.f_code[direction], shape)
            })
        };
        let forward = if has_forward || conceal {
            Some(vectors(0)?)
        } else {
            None
        };
        let backward = if has_backward {
            Some(vectors(1)?)
        } else {
            None
        };
        if conceal {
            start::literal(b, f.marker_bit, 1, 1, "marker_bit")?;
        }
        let pattern = if kind.has_pattern() {
            Some(b.scope(f.coded_block_pattern, |b| Patterns::read(b, ctx.chroma))?)
        } else {
            None
        };
        let blocks = Self::residual(b, ctx, intra, pattern)?;
        Ok(Self {
            macroblock_address_increment,
            column,
            macroblock_type: kind,
            motion_mode,
            dct_type,
            quantiser_scale_code,
            forward,
            backward,
            pattern,
            blocks,
        })
    }

    fn residual(
        b: &mut impl BitCursor,
        ctx: NonScalable<'_>,
        intra: bool,
        pattern: Option<Patterns>,
    ) -> VideoResult<Vec<Block>> {
        if !intra && pattern.is_none() {
            return Ok(Vec::new());
        }
        let count = match ctx.chroma {
            ChromaFormat::Yuv420 => BASE,
            ChromaFormat::Yuv422 => BASE + EXTRA_422,
            ChromaFormat::Yuv444 => BASE + EXTRA_444,
            ChromaFormat::Reserved(v) => return Err(unsupported("chroma_format", v)),
        };
        let table = if ctx.coding.intra_vlc_format {
            IntraVlc::One
        } else {
            IntraVlc::Zero
        };
        let coded = (0..count).filter(|&i| pattern.is_none_or(|p| p.coded(i)));
        let mut blocks = Vec::with_capacity(coded.clone().count());
        for i in coded {
            let coding = if intra {
                let component = if i < LUMA {
                    Component::Luma
                } else {
                    Component::Chroma
                };
                Coding::Intra { component, table }
            } else {
                Coding::NonIntra
            };
            let block = b.scope_indexed(Self::F.block, i.into(), |b| {
                Block::decode_traced_bits_with(b, coding)
            })?;
            blocks.push(block);
        }
        Ok(blocks)
    }
}
