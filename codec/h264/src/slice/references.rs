//! AVC reference list modifications, weighting and decoded reference picture
//! marking in slice headers. Picture-level DPB updates live in picture/dpb.rs.

use wire_codec::{BitCursor, FieldSpec};

use super::{SliceHeader, invalid, se, ue};
use crate::{errors::H264CodecResult, sps::Sps};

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
                    let op = ue(c, f.modification_of_pic_nums_idc, 3)?;
                    if op == 3 {
                        return Ok(None);
                    }
                    if i == count {
                        return Err(invalid("too many reference list modifications"));
                    }
                    Ok(Some(if op == 2 {
                        RefModification::LongTerm(index(
                            c,
                            f.long_term_pic_num,
                            limits.long_term_pics,
                        )?)
                    } else {
                        let diff = index(c, f.abs_diff_pic_num_minus1, limits.max_pic_num)? + 1;
                        if op == 0 {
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
                let op = ue(c, f.memory_management_control_operation, 6)?;
                Ok(Some(match op {
                    0 => return Ok(None),
                    // Unlike a list modification, an MMCO must point to a
                    // preceding short-term PicNum strictly within one wrap.
                    1 => Mmco::ForgetShort(
                        index(c, f.difference_of_pic_nums_minus1, limits.max_pic_num - 1)? + 1,
                    ),
                    2 => Mmco::ForgetLong(index(c, f.long_term_pic_num, limits.long_term_pics)?),
                    3 => Mmco::AssignLong {
                        difference: index(
                            c,
                            f.difference_of_pic_nums_minus1,
                            limits.max_pic_num - 1,
                        )? + 1,
                        index: index(c, f.long_term_frame_idx, limits.long_term_frames)?,
                    },
                    4 => Mmco::SetMaxLongPlusOne(ue(
                        c,
                        f.max_long_term_frame_idx_plus1,
                        limits.long_term_frames,
                    )?),
                    5 => Mmco::Reset,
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
