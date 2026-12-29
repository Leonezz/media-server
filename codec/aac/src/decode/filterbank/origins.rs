//! Physical inputs of the last core overlap-add. Sample support follows
//! the actual window geometry, including silence and asymmetric ELD tails.
//! The decoder retains ranges only, never packets or old analysis series.

use std::{ops::Range, sync::Arc};

use super::{
    ChannelEvidence, Context, Overlap, WindowSequence, WindowShape, Windowing, low_overlap_ramp,
    switched_ramp,
};
use crate::decode::{CouplingEvidence, PayloadBlock};

/// A nonempty coded range relative to its input payload. All blocks of
/// an ADTS frame share one payload beginning after the header and its CRC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInput {
    /// Zero for this input, one for its physical predecessor, etc.
    pub inputs_back: usize,
    pub bits: Range<usize>,
}

/// One interval of the core's final sum. The values already reside in
/// ChannelEvidence::windowed and ChannelEvidence::overlap. Sources name
/// the contributing streams and controls, not individual coefficients.
#[derive(Debug, PartialEq, Eq)]
pub struct WindowSpan {
    pub samples: Range<usize>,
    pub current: Vec<WindowInput>,
    pub previous: Vec<WindowInput>,
}

struct Tail {
    inputs_back: usize,
    remaining: usize,
    ranges: Arc<[Range<usize>]>,
}

pub(super) struct History {
    shape_bit: Option<usize>,
    tails: Vec<Tail>,
}

impl Overlap {
    pub(in crate::decode) fn trace(
        &mut self,
        ch: &mut ChannelEvidence,
        previous: Option<&Self>,
        initial: Option<WindowShape>,
        coupling: &[CouplingEvidence],
        block: PayloadBlock,
        analyze: bool,
    ) {
        let n = ch.spectrum.len();
        let prior = previous.and_then(|p| match &p.context {
            Context::Traced(origins) => Some(origins),
            _ => None,
        });
        let step = usize::from(block.index == 0);
        let offset = block.bit_offset;
        let inputs = ch.core_inputs(coupling);
        // Independent CCEs mix after this filterbank. The next block
        // still receives this channel's unmixed tail.
        let final_sum = inputs.independent.is_empty();
        let mut ranges = inputs.transform;
        for r in &mut ranges {
            *r = offset + r.start..offset + r.end;
        }
        let remaining = Windowing::Standard(ch.window_sequence)
            .short_tail_len(n)
            .unwrap_or_else(|| match ch.window_shape {
                WindowShape::LowOverlap => low_overlap_ramp(n).end,
                _ => self.samples.len(),
            });
        if analyze && final_sum && (previous.is_none() || prior.is_some()) {
            let left = super::left_shape(ch, previous, initial);
            ch.windows = spans(ch, &ranges, prior, left, offset, step);
        }
        let mut tails = vec![Tail {
            inputs_back: 0,
            remaining,
            ranges: ranges.into(),
        }];
        if let Some(prior) = prior {
            // The ELD kernel carries the last 11N/4 samples forward.
            // Only its first three quarters reach the third future block.
            tails.extend(
                prior
                    .tails
                    .iter()
                    .filter(|t| t.remaining > n)
                    .map(|t| Tail {
                        inputs_back: t.inputs_back + step,
                        remaining: t.remaining - n,
                        ranges: t.ranges.clone(),
                    }),
            );
        }
        self.context = Context::Traced(History {
            shape_bit: ch.window_bits.as_ref().map(|r| offset + r.end - 1),
            tails,
        });
    }
}

fn spans(
    ch: &ChannelEvidence,
    ranges: &[Range<usize>],
    prior: Option<&History>,
    left: WindowShape,
    offset: usize,
    step: usize,
) -> Vec<WindowSpan> {
    let n = ch.spectrum.len();
    let switched = matches!(
        ch.window_sequence,
        WindowSequence::EightShort | WindowSequence::LongStop
    );
    let (head_start, shape_range) = if switched {
        let ramp = switched_ramp(n);
        (ramp.start, ramp)
    } else if left == WindowShape::LowOverlap {
        (low_overlap_ramp(n).start, 0..n)
    } else {
        (0, 0..n)
    };
    let tails = prior.map_or(&[][..], |p| p.tails.as_slice());
    let mut out = Vec::new();
    let mut start = 0;
    while start < n {
        let mut end = n;
        let mut current = Vec::new();
        if start < head_start {
            // The leading zero is selected by window syntax alone.
            end = head_start;
            if let Some(bits) = &ch.window_bits {
                // A cold LD decoder uses this block's shape unless the
                // caller supplied a different initial left half.
                let own_shape = !switched && prior.is_none();
                current.push(WindowInput {
                    inputs_back: 0,
                    bits: offset + bits.start..offset + bits.end - usize::from(!own_shape),
                });
            }
        } else {
            current.extend(ranges.iter().cloned().map(|bits| WindowInput {
                inputs_back: 0,
                bits,
            }));
        }
        if shape_range.contains(&start)
            && let Some(bit) = prior.and_then(|p| p.shape_bit)
        {
            end = end.min(shape_range.end);
            current.push(WindowInput {
                inputs_back: step,
                bits: bit..bit + 1,
            });
        }
        let mut previous = Vec::new();
        for tail in tails.iter().filter(|t| t.remaining > start) {
            end = end.min(tail.remaining);
            previous.extend(tail.ranges.iter().cloned().map(|bits| WindowInput {
                inputs_back: tail.inputs_back + step,
                bits,
            }));
        }
        out.push(WindowSpan {
            samples: start..end,
            current,
            previous,
        });
        start = end;
    }
    out
}
