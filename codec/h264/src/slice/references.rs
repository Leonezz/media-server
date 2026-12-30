//! AVC reference list modifications, weighting and decoded reference picture
//! marking in slice headers. Picture-level DPB updates live in picture/dpb.rs.

use wire_codec::{BitCursor, FieldSpec};

use super::{SliceHeader, invalid, se, ue};
use crate::{errors::H264CodecResult, sps::Sps};

// The retained RefModification and Mmco values include operands and omit
// terminators. Use the wire operation codes for both dispatch and inspection.
mod modification {
    pub const SUBTRACT: u64 = 0;
    pub const ADD: u64 = 1;
    pub const LONG_TERM: u64 = 2;
    pub const END: u64 = 3;
}

wire_codec::value_table! {
    pub(super) ModificationIdc, "h264.modification_of_pic_nums_idc", media_standards::H264_V15, "Table 7-7",
    [
        (Exact(modification::SUBTRACT), Assigned, "Subtract", "Subtract the signalled difference from the predicted short-term picture number."),
        (Exact(modification::ADD), Assigned, "Add", "Add the signalled difference to the predicted short-term picture number."),
        (Exact(modification::LONG_TERM), Assigned, "Long-term picture", "Select the reference by its long-term picture number."),
        (Exact(modification::END), Assigned, "End", "End this reference list modification loop."),
    ]
}

wire_codec::value_table! {
    pub(super) MarkingMode, "h264.adaptive_ref_pic_marking_mode_flag", media_standards::H264_V15, "Table 7-8",
    [
        (Exact(0), Assigned, "Sliding window", "Retire short-term reference pictures in first-in, first-out order."),
        (Exact(1), Assigned, "Adaptive", "Apply the following memory management control operations."),
    ]
}

mod mmco {
    pub const END: u64 = 0;
    pub const FORGET_SHORT: u64 = 1;
    pub const FORGET_LONG: u64 = 2;
    pub const ASSIGN_LONG: u64 = 3;
    pub const SET_MAX_LONG: u64 = 4;
    pub const RESET: u64 = 5;
    pub const MARK_LONG: u64 = 6;
}

wire_codec::value_table! {
    pub(super) ControlOperation, "h264.memory_management_control_operation", media_standards::H264_V15, "Table 7-9",
    [
        (Exact(mmco::END), Assigned, "End", "End the reference marking operation loop."),
        (Exact(mmco::FORGET_SHORT), Assigned, "Forget short-term", "Mark the selected short-term picture as unused for reference."),
        (Exact(mmco::FORGET_LONG), Assigned, "Forget long-term", "Mark the selected long-term picture as unused for reference."),
        (Exact(mmco::ASSIGN_LONG), Assigned, "Assign long-term index", "Convert a short-term reference into a long-term reference at the specified index."),
        (Exact(mmco::SET_MAX_LONG), Assigned, "Set maximum index", "Set the maximum long-term frame index and retire references above it."),
        (Exact(mmco::RESET), Assigned, "Reset", "Retire all reference pictures and disable long-term frame indices."),
        (Exact(mmco::MARK_LONG), Assigned, "Mark current long-term", "Assign a long-term frame index to the current picture."),
    ]
}

/// One luma or chroma prediction entry from H.264 §7.4.3.2.
/// Absence in the weight table means the inferred unit weight and zero offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weight {
    pub scale: i8,
    pub offset: i8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictionWeights {
    pub luma_denom: u8,
    pub chroma_denom: Option<u8>,
    /// List, active reference index, then Y, Cb and Cr.
    pub lists: [Vec<[Option<Weight>; 3]>; 2],
}

/// Reference list modifications in bitstream order. Differences include
/// the implicit +1, while the syntax tree retains the coded minus-one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefModification {
    Subtract(u64),
    Add(u64),
    LongTerm(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefMarking {
    None,
    Idr { long_term: bool },
    Sliding,
    Adaptive(Vec<Mmco>),
}

impl RefMarking {
    /// §8.2.5.4. The DPB stores complete frames. An MMCO 1 pair can
    /// remove both fields of one short-term reference without leaving a
    /// partially retained frame. CurrPicNum equals 2*frame_num+1.
    pub(crate) fn paired(&self) -> Option<Self> {
        match self {
            Self::Idr { long_term: true } => None,
            Self::Adaptive(ops) => {
                let mut fields = Vec::new();
                for op in ops {
                    let &Mmco::ForgetShort(diff) = op else {
                        return None;
                    };
                    if diff < 2 {
                        return None;
                    }
                    fields.push(diff);
                }
                fields.sort_unstable();
                let (pairs, tail) = fields.as_chunks::<2>();
                let mut frames = Vec::with_capacity(pairs.len());
                for pair in pairs {
                    if !pair[0].is_multiple_of(2) || pair[1] != pair[0] + 1 {
                        return None;
                    }
                    frames.push(Mmco::ForgetShort(pair[0] / 2));
                }
                tail.is_empty().then_some(Self::Adaptive(frames))
            }
            other => Some(other.clone()),
        }
    }
}

/// Memory management control operations. Omit the terminating operation 0.
/// Short-term differences include the implicit +1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmco {
    ForgetShort(u64),
    ForgetLong(u64),
    AssignLong { difference: u64, index: u64 },
    SetMaxLongPlusOne(u64),
    Reset,
    MarkLong(u64),
}

/// Syntax bounds. Resolving the signalled indices against live pictures and
/// MaxLongTermFrameIdx requires the DPB at this point in decoding order.
pub(super) struct RefLimits {
    max_pic_num: u64,
    long_term_frames: u64,
    long_term_pics: u64,
}

impl RefLimits {
    pub(super) fn new(sps: &Sps, field: bool) -> Self {
        let per_frame = if field { 2 } else { 1 };
        let long_term_frames = sps.max_num_ref_frames.min(16);
        Self {
            max_pic_num: per_frame << (sps.log2_max_frame_num_minus4 + 4),
            long_term_frames,
            long_term_pics: long_term_frames * per_frame,
        }
    }
}

fn index(c: &mut impl BitCursor, field: FieldSpec, count: u64) -> H264CodecResult<u64> {
    c.try_map_ue(field, |v| {
        if v < count {
            Ok(v)
        } else {
            Err(invalid(format!(
                "{} outside 0..{count}",
                field.descriptor().name
            )))
        }
    })
}

impl SliceHeader {
    pub(super) fn modifications(
        c: &mut impl BitCursor,
        refs: &[u8],
        limits: &RefLimits,
    ) -> H264CodecResult<[Vec<RefModification>; 2]> {
        let f = &Self::F;
        let mut changes = [Vec::new(), Vec::new()];
        for (list, &count) in refs.iter().enumerate() {
            let (flag, entry) = if list == 0 {
                (f.ref_pic_list_modification_flag_l0, f.list0)
            } else {
                (f.ref_pic_list_modification_flag_l1, f.list1)
            };
            if !c.bit(flag)? {
                continue;
            }
            for i in 0..=count {
                let change = c.scope_indexed(entry, i.into(), |c| -> H264CodecResult<_> {
                    let op = ue(c, f.modification_of_pic_nums_idc, modification::END)?;
                    if op == modification::END {
                        return Ok(None);
                    }
                    if i == count {
                        return Err(invalid("too many reference list modifications"));
                    }
                    Ok(Some(if op == modification::LONG_TERM {
                        RefModification::LongTerm(index(
                            c,
                            f.long_term_pic_num,
                            limits.long_term_pics,
                        )?)
                    } else {
                        let diff = index(c, f.abs_diff_pic_num_minus1, limits.max_pic_num)? + 1;
                        if op == modification::SUBTRACT {
                            RefModification::Subtract(diff)
                        } else {
                            RefModification::Add(diff)
                        }
                    }))
                })?;
                let Some(change) = change else { break };
                changes[list].push(change);
            }
        }
        Ok(changes)
    }

    pub(super) fn weights(
        c: &mut impl BitCursor,
        refs: &[u8],
        chroma: bool,
    ) -> H264CodecResult<PredictionWeights> {
        let f = &Self::F;
        let luma_denom = ue(c, f.luma_log2_weight_denom, 7)? as u8;
        let chroma_denom = chroma
            .then(|| ue(c, f.chroma_log2_weight_denom, 7))
            .transpose()?
            .map(|n| n as u8);
        let mut lists = [Vec::new(), Vec::new()];
        for (list, &count) in refs.iter().enumerate() {
            let (scope, luma_flag, lw, lo, chroma_flag, cw, co) = if list == 0 {
                (
                    f.list0,
                    f.luma_weight_l0_flag,
                    f.luma_weight_l0,
                    f.luma_offset_l0,
                    f.chroma_weight_l0_flag,
                    f.chroma_weight_l0,
                    f.chroma_offset_l0,
                )
            } else {
                (
                    f.list1,
                    f.luma_weight_l1_flag,
                    f.luma_weight_l1,
                    f.luma_offset_l1,
                    f.chroma_weight_l1_flag,
                    f.chroma_weight_l1,
                    f.chroma_offset_l1,
                )
            };
            for i in 0..count {
                let mut entry = [None; 3];
                c.scope_indexed(scope, i.into(), |c| -> H264CodecResult<()> {
                    if c.bit(luma_flag)? {
                        entry[0] = Some(Weight {
                            scale: se(c, lw, -128, 127)? as i8,
                            offset: se(c, lo, -128, 127)? as i8,
                        });
                    }
                    if chroma && c.bit(chroma_flag)? {
                        for j in 0..2 {
                            c.scope_indexed(f.chroma, j, |c| -> H264CodecResult<()> {
                                entry[j as usize + 1] = Some(Weight {
                                    scale: se(c, cw, -128, 127)? as i8,
                                    offset: se(c, co, -128, 127)? as i8,
                                });
                                Ok(())
                            })?;
                        }
                    }
                    Ok(())
                })?;
                lists[list].push(entry);
            }
        }
        Ok(PredictionWeights {
            luma_denom,
            chroma_denom,
            lists,
        })
    }

    pub(super) fn non_idr_marking(
        c: &mut impl BitCursor,
        limits: &RefLimits,
    ) -> H264CodecResult<RefMarking> {
        let f = &Self::F;
        if !c.bit(f.adaptive_ref_pic_marking_mode_flag)? {
            return Ok(RefMarking::Sliding);
        }
        let mut operations = Vec::new();
        // Bound malformed unterminated operation lists independently of NAL size.
        for i in 0..64 {
            let operation = c.scope_indexed(f.operation, i, |c| -> H264CodecResult<_> {
                let op = ue(c, f.memory_management_control_operation, mmco::MARK_LONG)?;
                Ok(Some(match op {
                    mmco::END => return Ok(None),
                    // Unlike a list modification, an MMCO must point to a
                    // preceding short-term PicNum strictly within one wrap.
                    mmco::FORGET_SHORT => Mmco::ForgetShort(
                        index(c, f.difference_of_pic_nums_minus1, limits.max_pic_num - 1)? + 1,
                    ),
                    mmco::FORGET_LONG => {
                        Mmco::ForgetLong(index(c, f.long_term_pic_num, limits.long_term_pics)?)
                    }
                    mmco::ASSIGN_LONG => Mmco::AssignLong {
                        difference: index(
                            c,
                            f.difference_of_pic_nums_minus1,
                            limits.max_pic_num - 1,
                        )? + 1,
                        index: index(c, f.long_term_frame_idx, limits.long_term_frames)?,
                    },
                    mmco::SET_MAX_LONG => Mmco::SetMaxLongPlusOne(ue(
                        c,
                        f.max_long_term_frame_idx_plus1,
                        limits.long_term_frames,
                    )?),
                    mmco::RESET => Mmco::Reset,
                    _ => Mmco::MarkLong(index(c, f.long_term_frame_idx, limits.long_term_frames)?),
                }))
            })?;
            let Some(operation) = operation else {
                return Ok(RefMarking::Adaptive(operations));
            };
            operations.push(operation);
        }
        Err(invalid("unterminated H.264 memory management operations"))
    }
}
