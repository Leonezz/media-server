//! H.274 §8.36.1.2. Only a picture actually released by the DPB can
//! advance the base, fusion picture and TranslatorNN declaration. Neither
//! network bytes nor facial parameters enter this history.
use super::{OutputError, OutputResult, VvcOrderSignal, VvcSeiSource};
use crate::{VvcCodecResult, access::OutputSignals};
use codec_h26x::{VvcFaceVideoSignal as Signal, VvcSeiMessages};
use std::collections::{BTreeMap, BTreeSet};
use wire_codec::WireCodecError;

type Source<T> = VvcSeiSource<T>;

/// Role of the decoded picture for this GFV ID, determined by count zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcFaceVideoRole {
    Base,
    Fusion,
    Driving,
    /// A damaged or ignored declaration left no usable count-zero instance.
    Unknown,
}

/// Signalling at release, once per unique (gfv_id, gfv_cnt) in this PU.
/// Optional sources mean only what this stream and its history establish.
/// No image, model, generated content or inferred timestamp is returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcFaceVideoOutput<T> {
    pub gfv_id: u32,
    pub gfv_cnt: u16,
    /// First occurrence of this instance, relative to the full declaring AU.
    pub source: VvcSeiSource<T>,
    pub role: VvcFaceVideoRole,
    /// Output-order picture sources. These can differ from the source of
    /// the decoding-order field layout reported on the original AU.
    pub base: Option<VvcSeiSource<T>>,
    pub fusion: Option<VvcSeiSource<T>>,
    /// Source of a signalled translator, without any availability verdict.
    pub translator: Option<VvcSeiSource<T>>,
}

#[derive(Debug, Clone, Copy)]
struct Local {
    nal: usize,
    offset: u32,
    key: u32,
    count: u16,
    // None is an ignored network mode for an otherwise defined base ID.
    role: Option<VvcFaceVideoRole>,
    chroma_key: bool,
    network: bool,
}

impl Local {
    fn error<T>(&self, id: T, reason: &'static str) -> OutputError<T> {
        OutputError::Signal {
            id,
            reason,
            signal: VvcOrderSignal::FaceVideo {
                nal: self.nal,
                rbsp_offset: self.offset,
            },
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    records: Box<[Local]>,
    uncertain: bool,
}

#[derive(Clone, Debug)]
struct Sources<T> {
    base: Option<Source<T>>,
    fusion: Option<Source<T>>,
    translator: Option<Source<T>>,
    unavailable: bool,
}

#[derive(Clone, Debug)]
pub(super) struct History<T> {
    complete: bool,
    active: BTreeMap<u32, Sources<T>>,
    chroma_keys: BTreeSet<u32>,
}
impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            complete: false,
            active: BTreeMap::new(),
            chroma_keys: BTreeSet::new(),
        }
    }
}

// Separate hard bounds on pending declarations and active IDs, across
// all live layers and retired CLVSs whose pictures have not yet drained.
#[derive(Clone, Debug, Default)]
pub(super) struct Budget {
    queued: usize,
    active: usize,
}
fn reserve(value: usize) -> VvcCodecResult<usize> {
    let max = VvcSeiMessages::MAX_LAYER_TARGETS;
    if value > max {
        return Err(WireCodecError::LengthOverflow { value, max }.into());
    }
    Ok(value)
}
impl Budget {
    pub(super) fn retire<T>(&mut self, history: History<T>) {
        self.active -= history.active.len();
    }

    pub(super) fn queue<T>(
        &mut self,
        history: &mut History<T>,
        input: OutputSignals<'_>,
    ) -> VvcCodecResult<Queued> {
        use VvcFaceVideoRole::*;
        if input.face.starts {
            history.complete = !input.face.reduced;
        }
        let mut uncertain = input.face.reduced;
        let mut records = Vec::new();
        for (nal, offset, signal) in input.face.records() {
            let Signal::Face {
                id: key,
                count,
                base,
                fusion,
                network,
                chroma_key,
                ..
            } = signal
            else {
                uncertain = true;
                continue;
            };
            self.queued = reserve(self.queued + 1)?;
            let role = if count != 0 {
                Unknown
            } else if base {
                Base
            } else if fusion == Some(true) {
                Fusion
            } else {
                Driving
            };
            records.push(Local {
                nal,
                offset,
                key,
                count,
                role: (!signal.ignored_base()).then_some(role),
                chroma_key,
                network: network.is_some(),
            });
        }
        Ok(Queued {
            records: records.into_boxed_slice(),
            uncertain,
        })
    }

    pub(super) fn release<T: Copy>(
        &mut self,
        history: &mut History<T>,
        id: T,
        queued: Queued,
        out: &mut Vec<VvcFaceVideoOutput<T>>,
    ) -> OutputResult<T, ()> {
        use VvcFaceVideoRole::*;
        self.queued -= queued.records.len();
        // A temporal cut or an undecodable GFV may have replaced any
        // declaration. Do not assign old data to this or a later picture.
        if queued.uncertain {
            self.retire(std::mem::take(history));
        }
        let mut seen = BTreeSet::new();
        let mut roles = BTreeMap::new();
        // The chroma-key sentence says "first picture unit ... with
        // gfv_cnt equal to 0", without specifying an intervening other ID.
        // Compare only IDs common to consecutive such PUs in this layer.
        // A reserved-mode base is known not to be a fusion picture, but
        // an ignored-only PU cannot consume a check for another ID.
        if !history.chroma_keys.is_empty() {
            let mut advance = false;
            for m in queued.records.iter().filter(|m| m.count == 0) {
                if history.chroma_keys.contains(&m.key) && m.role != Some(Fusion) {
                    return Err(m.error(id, "GFV chroma key is not followed by a fusion picture"));
                }
                advance |= m.role.is_some();
            }
            if advance {
                history.chroma_keys.clear();
            }
        }
        for m in &queued.records {
            let source = Source {
                id,
                nal: m.nal,
                rbsp_offset: m.offset,
            };
            let state = match history.active.entry(m.key) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    self.active = reserve(self.active + 1)?;
                    e.insert(Sources {
                        base: None,
                        fusion: None,
                        translator: None,
                        unavailable: false,
                    })
                }
            };
            let Some(role) = m.role else {
                // §8.36.1.2 ends a base at the next same-ID base, and
                // selects the last TranslatorNN declaration. A reserved
                // mode supplies neither source. Fusion ends independently.
                state.base = None;
                state.translator = None;
                state.unavailable = true;
                continue;
            };
            // Identical copies have one output instance. For subsequent
            // declarations the last preceding translator is authoritative.
            if m.network {
                state.translator = Some(source);
                state.unavailable = false;
            }
            if !seen.insert((m.key, m.count)) {
                continue;
            }
            if m.count == 0 {
                if history.complete && !state.unavailable && state.base.is_none() && role != Base {
                    return Err(m.error(id, "first GFV in CLVS output order is not a base"));
                }

                if role == Base {
                    state.base = Some(source);
                }
                if role == Fusion {
                    state.fusion = Some(source);
                }
                if m.chroma_key {
                    history.chroma_keys.insert(m.key);
                }
                roles.insert(m.key, role);
            }
            // §8.36.1.2 calls TranslatorNN once for each unique count.
            // Check only declaration existence, under complete evidence.
            if history.complete && !state.unavailable && state.translator.is_none() {
                return Err(m.error(id, "missing GFV translator declaration in output order"));
            }
            out.push(VvcFaceVideoOutput {
                gfv_id: m.key,
                gfv_cnt: m.count,
                source,
                role: roles.get(&m.key).copied().unwrap_or(Unknown),
                base: state.base,
                fusion: state.fusion,
                translator: state.translator,
            });
        }
        if queued.uncertain {
            self.retire(std::mem::take(history));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_video_active_limit_counts_distinct_ids_across_histories_and_retires_them() {
        let max = VvcSeiMessages::MAX_LAYER_TARGETS;
        let mut budget = Budget {
            active: max - 1,
            queued: 0,
        };
        let mut a = History::default();
        let mut b = History::default();
        let mut events = Vec::new();
        let instance = || Queued {
            records: Box::new([Local {
                nal: 1,
                offset: 2,
                key: 7,
                count: 0,
                role: Some(VvcFaceVideoRole::Base),
                chroma_key: false,
                network: true,
            }]),
            uncertain: false,
        };
        for id in 0..3 {
            budget.queued = 1;
            budget.release(&mut a, id, instance(), &mut events).unwrap();
            assert_eq!((budget.queued, budget.active), (0, max));
        }
        budget.queued = 1;
        assert!(budget.release(&mut b, 3, instance(), &mut events).is_err());
        assert_eq!(events.len(), 3);
        assert_eq!(budget.active, max);
        budget.retire(a);
        budget.queued = 1;
        budget.release(&mut b, 4, instance(), &mut events).unwrap();
        assert_eq!(budget.active, max);
        budget.retire(b);
        assert_eq!(budget.active, max - 1);
    }
}
