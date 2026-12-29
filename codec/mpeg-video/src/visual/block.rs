//! Rectangular MPEG-4 Visual blocks (ISO/IEC 14496-2:2004 §§6.2.7, 7.4.1).
//! The caller selects the DC switch and coded-block pattern. The
//! ordinary VOP syntax ends at LAST, with no trailing EOB codeword.
//! Short headers, reversible VLC and studio profiles use other grammars.
mod codebooks;

use std::{
    borrow::Cow,
    num::{NonZeroI16, NonZeroU8},
};

use wire_codec::{BitCursor, BitInspectWith, InspectLabel, WireSchema};

pub use crate::dc::Component;
use crate::{VideoError, VideoResult, dc::DcSize, error::invalid};

pub const BLOCK_SIZE: usize = 64;
const RUN_BITS: u32 = 6;
const LEVEL_BITS: u32 = 12;
const FORBIDDEN_LEVEL: i16 = -(1 << (LEVEL_BITS - 1));
const DC_MARKER_THRESHOLD: u8 = 8;

/// An uncoded block with no separate DC has no syntax to consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    IntraDc {
        component: Component,
        ac_coded: bool,
    },
    IntraTexture,
    Inter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_intra_dc",spec=media_standards::ISO_14496_2_2004,syntax="6.2.7",semantics="7.4.1.1")]
#[wire_transient(
    marker_bit,
    doc = "Required separator after a differential longer than eight bits."
)]
pub struct IntraDc {
    /// VLC for the number of additional DC bits, selected by component.
    #[wire(binary)]
    dct_dc_size: DcSize,
    /// Additional bits before the signed mapping in Table B.15.
    dct_dc_differential: u16,
}
impl IntraDc {
    fn read(b: &mut impl BitCursor, component: Component) -> VideoResult<Self> {
        let f = Self::F;
        let table = match component {
            Component::Luma => &codebooks::LUMA,
            Component::Chroma => &codebooks::CHROMA,
        };
        let size = b.vlc(f.dct_dc_size, table)?;
        let raw = if size.0 == 0 {
            0
        } else {
            b.u16_bits(f.dct_dc_differential, size.0.into())?
        };
        if size.0 > DC_MARKER_THRESHOLD {
            super::marker(b, f.marker_bit)?;
        }
        Ok(Self {
            dct_dc_size: size,
            dct_dc_differential: raw,
        })
    }

    pub fn size(self) -> u8 {
        self.dct_dc_size.0
    }
    pub fn raw(self) -> u16 {
        self.dct_dc_differential
    }
    pub fn delta(self) -> i16 {
        self.dct_dc_size.difference(self.dct_dc_differential)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Event {
    last: bool,
    run: u8,
    magnitude: NonZeroU8,
}
impl Event {
    const fn new(last: bool, run: u8, level: u8) -> Self {
        Self {
            last,
            run,
            magnitude: NonZeroU8::new(level).expect("non-zero table level"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Symbol {
    Event(Event),
    Escape,
}
impl InspectLabel for Symbol {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(match self {
            Self::Event(e) => format!(
                "last {}, run {}, level {}",
                u8::from(e.last),
                e.run,
                e.magnitude
            )
            .into(),
            Self::Escape => "Escape".into(),
        })
    }
}

/// The prefix following ESC selects one of three normal VOP modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum EscapeMode {
    Level,
    Run,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extension {
    None,
    Level { max_level: u8 },
    Run { max_run: u8 },
}

/// Keep the actual VLC event, its independent sign bit and the selected
/// table's adjustment. No second run or level is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_variable_coefficient",spec=media_standards::ISO_14496_2_2004,syntax="6.2.7",semantics="7.4.1.3")]
pub struct Variable {
    /// Regular VLC following an escape, before its run or level adjustment.
    #[wire(binary)]
    event: Event,
    /// A set bit negates the entire magnitude, including the extension.
    sign: bool,
    #[wire(skip)]
    extension: Extension,
}
impl Variable {
    fn run_for(event: Event, extension: Extension) -> u8 {
        match extension {
            Extension::Run { max_run } => event.run + max_run + 1,
            _ => event.run,
        }
    }
    fn level(self) -> NonZeroI16 {
        let mut n = NonZeroI16::from(self.event.magnitude);
        if let Extension::Level { max_level } = self.extension {
            n = NonZeroI16::new(n.get() + i16::from(max_level))
                .expect("positive bounded VLC level");
        }
        if self.sign { -n } else { n }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(id="visual_fixed_coefficient",spec=media_standards::ISO_14496_2_2004,syntax="6.2.7",semantics="Table B.18")]
#[wire_transient(
    marker_bit,
    doc = "Required separator on each side of the twelve-bit level."
)]
pub struct Fixed {
    /// Set on the last nonzero coefficient of this block.
    last: bool,
    /// Number of preceding zero coefficients.
    run: u8,
    /// Signed two's-complement level excluding zero and the reserved minimum.
    level: NonZeroI16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coefficient {
    Variable(Variable),
    Fixed(Fixed),
}
impl Coefficient {
    pub fn last(self) -> bool {
        match self {
            Self::Variable(v) => v.event.last,
            Self::Fixed(v) => v.last,
        }
    }
    pub fn run(self) -> u8 {
        match self {
            Self::Variable(v) => Variable::run_for(v.event, v.extension),
            Self::Fixed(v) => v.run,
        }
    }
    pub fn level(self) -> NonZeroI16 {
        match self {
            Self::Variable(v) => v.level(),
            Self::Fixed(v) => v.level,
        }
    }
    pub fn escape(self) -> Option<EscapeMode> {
        match self {
            Self::Variable(v) => match v.extension {
                Extension::None => None,
                Extension::Level { .. } => Some(EscapeMode::Level),
                Extension::Run { .. } => Some(EscapeMode::Run),
            },
            Self::Fixed(_) => Some(EscapeMode::Fixed),
        }
    }
}

// The next symbol must have at least one free position when LAST is zero.
// Reject a bad run before consuming a sign or a marker from the next unit.
fn check_run(position: usize, last: bool, run: u8) -> VideoResult<()> {
    let required = position + usize::from(run) + usize::from(!last);
    if required >= BLOCK_SIZE {
        return Err(invalid("coefficient_position", required as u64));
    }
    Ok(())
}

impl Fixed {
    fn read(b: &mut impl BitCursor, position: usize) -> VideoResult<Self> {
        let f = Self::F;
        let last = b.try_map_bit(f.last, |last| {
            check_run(position, last, 0)?;
            Ok::<_, VideoError>(last)
        })?;
        let run = b.u8_bits(f.run, RUN_BITS)?;
        check_run(position, last, run).map_err(|e| b.field_error(f.run, e))?;
        super::marker(b, f.marker_bit)?;
        let raw = b.signed_bits(f.level, LEVEL_BITS)? as i16;
        let level = NonZeroI16::new(raw)
            .filter(|_| raw != FORBIDDEN_LEVEL)
            .ok_or_else(|| b.field_error(f.level, invalid("level", raw.unsigned_abs())))?;
        super::marker(b, f.marker_bit)?;
        Ok(Self { last, run, level })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(id="visual_block",spec=media_standards::ISO_14496_2_2004,syntax="6.2.7",semantics="7.4.1")]
#[wire_scope(dc, doc = "Separately coded intra DC coefficient.")]
#[wire_scope(
    coefficient,
    doc = "One nonzero coefficient including its optional escape."
)]
#[wire_transient(
    escape_mode,
    binary,
    doc = "Selects level extension, run extension or a fixed-length coefficient."
)]
pub struct Block {
    #[wire(skip)]
    dc: Option<IntraDc>,
    /// Texture VLC or escape prefix, followed by any required fields.
    #[wire(binary)]
    tcoef: Vec<Coefficient>,
}
impl Block {
    pub fn dc(&self) -> Option<IntraDc> {
        self.dc
    }
    /// Scan-order values, including DC only when coded as texture.
    pub fn coefficients(&self) -> &[Coefficient] {
        &self.tcoef
    }

    fn coefficient(
        b: &mut impl BitCursor,
        book: &codebooks::Book,
        position: usize,
    ) -> VideoResult<Coefficient> {
        let f = Self::F;
        let (event, extension, field) = match b.vlc(f.tcoef, &book.codes)? {
            Symbol::Event(v) => (v, Extension::None, f.tcoef),
            Symbol::Escape => {
                let mode = b.vlc(f.escape_mode, &codebooks::ESCAPE_MODE)?;
                if mode == EscapeMode::Fixed {
                    return Fixed::read(b, position).map(Coefficient::Fixed);
                }
                if mode == EscapeMode::Run {
                    // RMAX + 1 skips at least one slot, even before the
                    // next VLC tells us the run or the LAST flag.
                    check_run(position, true, 1).map_err(|e| b.field_error(f.escape_mode, e))?;
                }
                let field = Variable::F.event;
                let Symbol::Event(v) = b.vlc(field, &book.codes)? else {
                    return Err(b.field_error(field, invalid("nested_escape", 1u8)));
                };
                let ext = if mode == EscapeMode::Level {
                    Extension::Level {
                        max_level: book.max_level(v),
                    }
                } else {
                    Extension::Run {
                        max_run: book.max_run(v),
                    }
                };
                (v, ext, field)
            }
        };
        check_run(position, event.last, Variable::run_for(event, extension))
            .map_err(|e| b.field_error(field, e))?;
        let sign = b.bit(Variable::F.sign)?;
        Ok(Coefficient::Variable(Variable {
            event,
            extension,
            sign,
        }))
    }
}

impl BitInspectWith<Coding> for Block {
    type Error = VideoError;
    fn decode_traced_bits_with<C: BitCursor>(b: &mut C, coding: Coding) -> VideoResult<Self> {
        let f = Self::F;
        let (dc, book) = match coding {
            Coding::IntraDc {
                component,
                ac_coded,
            } => {
                let dc = Some(b.scope(f.dc, |b| IntraDc::read(b, component))?);
                if !ac_coded {
                    return Ok(Self {
                        dc,
                        tcoef: Vec::new(),
                    });
                }
                (dc, &codebooks::INTRA)
            }
            Coding::IntraTexture => (None, &codebooks::INTRA),
            Coding::Inter => (None, &codebooks::INTER),
        };
        let mut position = usize::from(dc.is_some());
        let mut tcoef = Vec::new();
        loop {
            let event = b.scope_indexed(f.coefficient, tcoef.len() as u32, |b| {
                Self::coefficient(b, book, position)
            })?;
            // check_run bounds both the scan and the number of allocations.
            position += usize::from(event.run()) + 1;
            tcoef.push(event);
            if event.last() {
                return Ok(Self { dc, tcoef });
            }
        }
    }
}
