//! Bounded inspection of one physical byte. An MCU need not start on a
//! byte boundary. A progressive EOB run can even cross many implicit MCUs
//! between two bits in the same byte. Keep only the MCUs contributing bits
//! to the byte, and the one currently being validated in case it fails.
use std::ops::Range;

use bytes::Bytes;
use wire_codec::{
    BitCursor, BitGroupRange, Graft, GraftError, InspectReport, ScopeSpec, SyntaxTree, WireInspect,
};

use crate::{EntropySegment, JpegImage};

use super::{
    DecodeError, DecodeResult, Plan, block::EndRun, entropy::Bits, error::invalid, idct::Block,
    layout::MAX_COMPONENTS, scan,
};

/// Inspect a complete image, including the entropy symbols covering one
/// byte (image-relative). Without a focus, start at the first entropy byte.
/// A marker focus leaves the entropy intervals folded. The decoder still
/// validates every interval through the first error, in transmission order.
pub fn inspect(
    raw: Bytes,
    focus: Option<usize>,
    cancelled: &mut dyn FnMut() -> bool,
) -> InspectReport<JpegImage, DecodeError> {
    if cancelled() {
        return InspectReport {
            parsed: Err(DecodeError::Cancelled),
            tree: SyntaxTree::default(),
        };
    }
    let InspectReport { parsed, mut tree } = JpegImage::inspect_bytes(raw.clone());
    let parsed = (|| {
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        let image = parsed?;
        if let Some(byte) = focus
            && byte >= raw.len()
        {
            return Err(invalid("focus_byte", byte as i64));
        }
        let plan = Plan::prepare(&image)?;
        let view = Inspector {
            focus,
            tree: &mut tree,
            next: 0,
        };
        scan::read(
            &raw,
            &plan,
            image.frame().precision,
            scan::Request::Inspect(view),
            cancelled,
        )?;
        if cancelled() {
            return Err(DecodeError::Cancelled);
        }
        Ok(image)
    })();
    InspectReport { parsed, tree }
}

/// The marker grammar and the decoder visit entropy intervals in file
/// order. Keep a single forward cursor into the original tree. Grafting
/// only appends children and never renumbers the following restart fields.
pub(super) struct Inspector<'a> {
    focus: Option<usize>,
    tree: &'a mut SyntaxTree,
    next: usize,
}

/// Only successfully decoded MCUs can become folded ranges. A failed
/// interval keeps its raw bytes if there is no room for the failure tree.
pub(super) enum Detail {
    Folded,
    Validated(SyntaxTree),
    Failed(SyntaxTree),
}

impl Inspector<'_> {
    pub fn window(&self, range: &Range<usize>) -> Window {
        let focus = match self.focus {
            Some(byte) => range.contains(&byte).then_some(byte),
            None => (self.next == 0).then_some(range.start),
        };
        Window::new(focus)
    }

    pub fn attach(
        &mut self,
        range: Range<usize>,
        mcus: Range<usize>,
        total: usize,
        detail: Detail,
    ) -> DecodeResult<()> {
        let fields = &mut self.tree.nodes[self.next..];
        let Some(index) = fields
            .iter()
            .position(|node| node.desc == EntropySegment::F.range.descriptor())
        else {
            self.next = self.tree.nodes.len();
            if self.tree.output_budget_exhausted {
                return Ok(());
            }
            return Err(invalid("entropy_field", range.start as i64));
        };
        self.next += index + 1;
        let field = &mut fields[index];
        if field.span.byte_range() != range {
            return Err(invalid("entropy_offset", range.start as i64));
        }
        let parent = field.id;
        let validated = !matches!(&detail, Detail::Failed(_));
        if let Detail::Validated(detail) | Detail::Failed(detail) = detail {
            let root = detail
                .root()
                .ok_or_else(|| invalid("entropy_root", range.start as i64))?;
            match self.tree.try_graft(
                parent,
                Graft::Selected {
                    tree: &detail,
                    roots: &[root.id],
                    byte_shift: range.start as u32,
                },
            ) {
                Ok(_) => return Ok(()),
                Err(GraftError::Budget | GraftError::Depth) => {
                    self.tree.mark_output_budget_exhausted()
                }
                Err(e) => return Err(e.into()),
            }
        }
        if validated {
            self.tree.nodes[parent.index()].value = groups(mcus, total)?.into();
        }
        Ok(())
    }
}

fn groups(range: Range<usize>, total: usize) -> DecodeResult<BitGroupRange> {
    // Bounded by the padded sample budget, in units of 64 samples.
    Ok(BitGroupRange::try_new(
        range.start as u32..range.end as u32,
        total as u32,
    )?)
}

#[derive(Clone)]
pub(super) struct State {
    pub bits: Bits,
    pub predictors: [i32; MAX_COMPONENTS],
    pub pending: Option<EndRun>,
}

impl State {
    pub fn at(start: usize) -> Self {
        Self {
            bits: Bits::at(start),
            predictors: [0; MAX_COMPONENTS],
            pending: None,
        }
    }
}

// Each data unit occurs at most once per scan. Retaining its pre-scan
// coefficients allows refinement replay without cloning an entire plane
// or applying the refinement twice to the image.
struct Saved {
    mcu: usize,
    state: State,
    blocks: Vec<Block>,
}

pub(super) struct Window {
    focus: Option<usize>,
    page: Vec<Saved>,
    current: Option<Saved>,
    scratch: Vec<Block>,
    end: Option<State>,
}

impl Window {
    fn new(focus: Option<usize>) -> Self {
        Self {
            focus,
            page: Vec::new(),
            current: None,
            scratch: Vec::new(),
            end: None,
        }
    }

    pub fn selected(&self) -> bool {
        self.focus.is_some()
    }

    pub fn begin(&mut self, mcu: usize, state: &State) {
        self.current = Some(Saved {
            mcu,
            state: state.clone(),
            blocks: std::mem::take(&mut self.scratch),
        });
    }

    pub fn save(&mut self, block: &Block) {
        self.current
            .as_mut()
            .expect("MCU in progress")
            .blocks
            .push(*block);
    }

    pub fn commit(&mut self, end: usize) {
        let mut saved = self.current.take().expect("MCU in progress");
        let start = saved.state.bits.position();
        if start < end
            && self
                .focus
                .is_some_and(|byte| start / 8 <= byte && byte <= (end - 1) / 8)
        {
            self.page.push(saved);
        } else {
            saved.blocks.clear();
            self.scratch = saved.blocks;
        }
    }

    pub fn tail(&mut self, state: &State) {
        self.end = Some(state.clone());
    }

    pub fn replay(mut self, range: Range<usize>, total: usize) -> Replay {
        // An open MCU is the one which failed. Re-read it through the
        // same grammar for its diagnostic. No suffix here is validated.
        if let Some(failed) = self.current {
            self.page.push(failed);
        }
        Replay {
            page: self.page.into_iter(),
            blocks: Vec::new().into_iter(),
            tail: self.end,
            range,
            total,
        }
    }
}

pub(super) struct Replay {
    page: std::vec::IntoIter<Saved>,
    blocks: std::vec::IntoIter<Block>,
    tail: Option<State>,
    range: Range<usize>,
    total: usize,
}

impl Replay {
    pub fn advance(
        &mut self,
        b: &mut impl BitCursor,
        scope: ScopeSpec,
        state: &mut State,
    ) -> DecodeResult<Option<usize>> {
        let (index, next) = if let Some(saved) = self.page.next() {
            self.blocks = saved.blocks.into_iter();
            (Some(saved.mcu), saved.state)
        } else {
            (
                None,
                self.tail
                    .take()
                    .ok_or_else(|| invalid("entropy_replay_end", self.range.end as i64))?,
            )
        };
        let end = index.unwrap_or(self.range.end);
        let bits = next
            .bits
            .position()
            .checked_sub(state.bits.position())
            .ok_or_else(|| invalid("entropy_order", end as i64))?;
        if self.range.start < end {
            // T.81 image bytes are capped well below u32::MAX / 8.
            b.omitted_groups(
                scope,
                groups(self.range.start..end, self.total)?,
                bits as u32,
            )?;
        } else if bits != 0 || self.range.start != end {
            return Err(invalid("entropy_gap", end as i64));
        }
        self.range.start = end + 1;
        *state = next;
        Ok(index)
    }

    pub fn block(&mut self) -> DecodeResult<Block> {
        self.blocks
            .next()
            .ok_or_else(|| invalid("entropy_replay_blocks", self.range.start as i64))
    }
}
