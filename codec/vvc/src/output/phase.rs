//! H.274 §8.29.2. Each cropped luma grid is its own persistence
//! domain. A change of picture size does not cancel previous phases.
use super::{VvcDisplayOutput, VvcDisplayState, VvcSeiSource};
use crate::{VvcCodecResult, access::OutputSignals};
use codec_h26x::{VvcPhaseIndication, VvcSeiMessages};
use std::{collections::BTreeMap, sync::Arc};
use wire_codec::WireCodecError;

type Grid = (u32, u32);
type State = VvcDisplayState<VvcPhaseIndication>;
pub(super) type History<T> = Arc<BTreeMap<Grid, (VvcSeiSource<T>, State)>>;

#[derive(Clone, Copy, Debug)]
pub(super) struct Queued {
    grid: Option<Grid>,
    local: Option<(usize, u32, Option<VvcPhaseIndication>)>,
}

impl Queued {
    pub(super) fn capture(input: OutputSignals<'_>) -> Self {
        Self {
            grid: input.cropped_luma(),
            local: input.phase,
        }
    }

    pub(super) fn release<T: Copy>(
        self,
        id: T,
        history: &mut Option<History<T>>,
        entries: &mut usize,
        out: &mut Vec<VvcDisplayOutput<T, VvcPhaseIndication>>,
    ) -> VvcCodecResult<()> {
        let Some(grid) = self.grid else { return Ok(()) };
        let old = history.as_ref().and_then(|table| table.get(&grid)).copied();
        let (source, state) = if let Some((nal, rbsp_offset, signal)) = self.local {
            // Replacing a declaration for a known size always fits.
            // Bound distinct sizes across all active and draining CLVSs.
            if old.is_none() {
                if *entries >= VvcSeiMessages::MAX_LAYER_TARGETS {
                    return Err(WireCodecError::LengthOverflow {
                        value: *entries + 1,
                        max: VvcSeiMessages::MAX_LAYER_TARGETS,
                    }
                    .into());
                }
                *entries += 1;
            }
            let new = (
                VvcSeiSource {
                    id,
                    nal,
                    rbsp_offset,
                },
                signal.map_or(State::Unknown, State::Signalled),
            );
            Arc::make_mut(history.get_or_insert_with(History::default)).insert(grid, new);
            new
        } else if let Some(old) = old {
            old
        } else {
            return Ok(());
        };
        out.push(VvcDisplayOutput { id, source, state });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VvcCodecError;
    #[test]
    fn a_missing_grid_does_not_consume_space_and_updates_fit_at_capacity() {
        let max = VvcSeiMessages::MAX_LAYER_TARGETS;
        let mut entries = max - 1;
        let mut history = None;
        let mut out = Vec::new();
        let update = |grid| Queued {
            grid,
            local: Some((2, 2, None)),
        };
        let local = update(Some((64, 48)));
        update(None)
            .release(0, &mut history, &mut entries, &mut out)
            .unwrap();
        assert_eq!(entries, max - 1);
        for id in 1..=2 {
            local
                .release(id, &mut history, &mut entries, &mut out)
                .unwrap();
            assert_eq!(entries, max);
        }
        assert!(
            matches!(update(Some((64,64))).release(3,&mut history,&mut entries,&mut out),
           Err(VvcCodecError::Wire(WireCodecError::LengthOverflow {value,..})) if value==max+1)
        );
        assert!(out.iter().map(|e| e.source.id).eq([1, 2]));
        assert_eq!(history.unwrap().len(), 1);
    }
}
