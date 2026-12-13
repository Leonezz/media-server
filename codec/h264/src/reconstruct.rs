//! Optional macroblock inspection for single-slice progressive AVC. The picture
//! tracker supplies POC and ordered reference slots. The entropy decoder keeps
//! its own coded reference planes and collocated vectors for B prediction.

use std::collections::BTreeMap;

use h264r_common::{
    bits::{BitReader, strip_emulation_prevention},
    frame::FrameBuf,
    nal::NalUnit,
    params::{Pps, Sps},
};
use h264r_decoder::{
    cabac::CabacDecoder,
    cabac_mb::decode_cabac_slice,
    dpb::{Dpb, DpbPicture, RefStatus},
    mb::{PictureState, deblock_picture, decode_cavlc_slice},
    slice::{SliceHeader, SliceType},
};

use crate::{
    errors::{H264CodecError, H264CodecResult},
    slice::ParameterSets,
    sps::chroma_format_idc::ChromaFormatIdc,
};

pub use codec_h26x::block::{BlockRect, MotionVector, Prediction};

fn invalid(message: &'static str) -> H264CodecError {
    H264CodecError::SyntaxError(message.to_owned())
}

/// An indexed picture. IDs are opaque, including in streams with repeated POCs.
pub struct AccessUnit<'a> {
    pub id: u32,
    /// Before reference marking, which can reset the retained POC to zero.
    pub prediction_poc: i64,
    pub parameters: &'a ParameterSets,
    pub nal: &'a [u8],
    pub lists: [Vec<Option<u32>>; 2],
}

/// Borrow the primary decoder's visible I420 planes, including row padding.
/// Checking a replayed reference does not require a second preview copy.
pub struct Preview<'a> {
    pub width: u32,
    pub height: u32,
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

#[derive(Default)]
pub struct Reconstructor {
    dpb: Dpb,
    // Preserve picture identity for temporal direct prediction. The backend
    // retains only POCs and may fall back to slot zero on a failed lookup.
    slots: BTreeMap<i64, [Vec<Option<u32>>; 2]>,
}

struct ParsedSlice<'a> {
    sps: Sps,
    pps: Pps,
    sh: SliceHeader,
    reader: BitReader<'a>,
}

impl<'a> ParsedSlice<'a> {
    fn parse(unit: &AccessUnit<'_>, nal: &'a NalUnit) -> H264CodecResult<Self> {
        let (indexed, sequence) = unit.parameters.parse_slice(unit.nal)?;
        if !sequence.frame_mbs_only()
            || sequence.get_bit_depth_luma_minus8().unwrap_or(0) != 0
            || sequence.get_bit_depth_chroma_minus8().unwrap_or(0) != 0
            || sequence
                .get_chroma_format_idc()
                .is_some_and(|c| c != ChromaFormatIdc::Chroma420)
        {
            return Err(invalid("AVC blocks require progressive 8-bit 4:2:0"));
        }
        // Bound coded dimensions before allocating any picture-sized arrays,
        // independently of the crop or the capacity advertised by the SPS.
        let cols = sequence.pic_width_in_mbs_minus1.saturating_add(1);
        let rows = sequence.pic_height_in_map_units_minus1.saturating_add(1);
        if cols.saturating_mul(rows) > 139_264 || sequence.max_num_ref_frames > 16 {
            return Err(invalid("AVC picture exceeds decoder limits"));
        }
        let (sps, pps) = unit
            .parameters
            .decoder_ebsp(indexed.pic_parameter_set_id)
            .ok_or_else(|| invalid("missing AVC parameter sets"))?;
        let sps = Sps::parse(&strip_emulation_prevention(sps)?)?;
        let pps = Pps::parse(&strip_emulation_prevention(pps)?, Some(&sps))?;
        let mut reader = BitReader::new(&nal.rbsp);
        let sh = SliceHeader::parse(&mut reader, nal.header, &sps, &pps)?;
        let active_refs = match sh.slice_type {
            SliceType::I => [0, 0],
            SliceType::P => [sh.num_ref_idx_l0_active, 0],
            SliceType::B => [sh.num_ref_idx_l0_active, sh.num_ref_idx_l1_active],
        };
        if sh.first_mb_in_slice != 0
            || sh.nal_ref_idc != indexed.nal_ref_idc
            || active_refs != indexed.active_refs
            || sh.pps_id != pps.id
            || pps.sps_id != sps.id
            || sh.frame_num != u32::from(indexed.frame_num)
            || i64::from(sh.slice_qp_y)
                != 26 + i64::from(pps.pic_init_qp_minus26) + indexed.slice_qp_delta
            || u64::from(sps.width_in_mbs) != cols
            || u64::from(sps.height_in_mbs) != rows
            || sps.display_width() == 0
            || sps.display_height() == 0
            || u64::from(sps.display_width()) != sequence.get_video_width()
            || u64::from(sps.display_height()) != sequence.get_video_height()
            || unit.lists.each_ref().map(Vec::len) != indexed.active_refs.map(usize::from)
        {
            return Err(invalid("AVC slice disagrees with the picture index"));
        }
        // This backend only publishes one list for a skipped CAVLC B block.
        // Never infer bi-prediction or manufacture a second reference.
        if !pps.entropy_coding_mode_flag && sh.slice_type == SliceType::B {
            return Err(invalid("CAVLC B-slice motion is unavailable"));
        }
        // The CAVLC inter path does not consume transform_size_8x8_flag.
        if !pps.entropy_coding_mode_flag
            && sh.slice_type == SliceType::P
            && pps.transform_8x8_mode_flag
        {
            return Err(invalid(
                "CAVLC P-slices with 8×8 transforms enabled are unsupported",
            ));
        }
        Ok(Self {
            sps,
            pps,
            sh,
            reader,
        })
    }
}

impl Reconstructor {
    /// Check every decoded picture against the primary decoder before retaining it.
    /// Intermediate references skip map allocation and display-order queuing.
    pub fn decode(
        &mut self,
        unit: AccessUnit<'_>,
        preview: Preview<'_>,
        capture_map: bool,
    ) -> H264CodecResult<Option<AvcBlockMap>> {
        let nal = NalUnit::parse(unit.nal)?;
        let ParsedSlice {
            sps,
            pps,
            sh,
            mut reader,
        } = ParsedSlice::parse(&unit, &nal)?;
        if !preview.valid_layout(sps.display_width(), sps.display_height()) {
            return Err(invalid("AVC preview layout disagrees with the SPS"));
        }
        let poc =
            i32::try_from(unit.prediction_poc).map_err(|_| invalid("AVC POC out of range"))?;
        let [l0, l1] = unit.lists.each_ref().map(|list| self.resolve(list, &sps));
        let (l0, l1) = (l0?, l1?);
        // The frame stays at coded size. Even cropped samples can be used by
        // motion compensation. No output queue uses this opaque timestamp.
        let mut frame = FrameBuf::new(
            sps.coded_width(),
            sps.coded_height(),
            sps.color_facts(),
            i64::from(unit.id),
        )?;
        let mut state = PictureState::new(
            sps.width_in_mbs as usize,
            sps.height_in_mbs as usize,
            u8::MAX,
        );
        state.cur_poc = poc;
        if pps.entropy_coding_mode_flag {
            while !reader.is_byte_aligned() {
                if !reader.read_bit("cabac_alignment_one_bit")? {
                    return Err(invalid("invalid CABAC alignment"));
                }
            }
            let mut decoder = CabacDecoder::new(
                reader.remaining_aligned_bytes("cabac_slice_data")?,
                sh.slice_type.to_code() as u8,
                sh.cabac_init_idc,
                sh.slice_qp_y,
            )?;
            decode_cabac_slice(
                &mut decoder,
                &sps,
                &pps,
                &sh,
                &self.dpb,
                &l0,
                &l1,
                &mut frame,
                &mut state,
            )?;
        } else {
            decode_cavlc_slice(
                &mut reader,
                &sps,
                &pps,
                &sh,
                &self.dpb,
                &l0,
                &l1,
                &mut frame,
                &mut state,
            )?;
            if reader.more_rbsp_data() || !reader.read_bit("rbsp_stop_one_bit")? {
                return Err(invalid("invalid CAVLC slice ending"));
            }
        }
        // Every decoded macroblock, including skips and PCM, overwrites the
        // sentinel. An early end_of_slice_flag must never yield default cells.
        if state.mb_qp.iter().any(|&qp| qp > 51) {
            return Err(invalid("incomplete AVC macroblock coverage"));
        }
        if sh.slice_type == SliceType::B
            && !sh.direct_spatial_mv_pred_flag
            && state.b4_is_direct.contains(&true)
        {
            let col = l1
                .first()
                .and_then(|&i| self.dpb.get(i))
                .ok_or_else(|| invalid("missing AVC collocated reference"))?;
            let slots = self
                .slots
                .get(&col.frame.pts)
                .ok_or_else(|| invalid("missing AVC collocated reference lists"))?;
            check_temporal_direct(
                &state,
                sps.direct_8x8_inference_flag,
                [&col.ref_idx_l0, &col.ref_idx_l1],
                slots,
                &unit.lists[0],
            )?;
        }
        deblock_picture(&mut frame, &state, &pps, &sh);
        let crop = BlockRect {
            x: sps.crop.left,
            y: sps.crop.top,
            width: sps.display_width(),
            height: sps.display_height(),
        };
        if !preview.matches(&frame, crop) {
            return Err(invalid("AVC block reconstruction differs from the preview"));
        }
        let map = if capture_map {
            let pocs = [&l0, &l1].map(|refs| {
                refs.iter()
                    .map(|&i| self.dpb.get(i).map(|pic| pic.poc))
                    .collect::<Vec<_>>()
            });
            Some(AvcBlockMap::capture(
                &state,
                crop,
                &sh,
                pps.entropy_coding_mode_flag,
                pocs,
            )?)
        } else {
            None
        };
        if sh.nal_ref_idc != 0 {
            let reference = DpbPicture {
                frame,
                poc,
                frame_num: sh.frame_num,
                frame_num_wrap: sh.frame_num as i32,
                ref_status: RefStatus::Unused,
                needed_for_output: false,
                mv_l0: state.mv_l0,
                ref_idx_l0: state.ref_idx_l0,
                ref_poc_l0: state.ref_poc_l0,
                mv_l1: state.mv_l1,
                ref_idx_l1: state.ref_idx_l1,
                ref_poc_l1: state.ref_poc_l1,
            };
            self.dpb.insert_picture(&sps, &sh, reference)?;
            if self.dpb.get(16).is_some() {
                return Err(invalid("AVC reference buffer exceeded 16 pictures"));
            }
            self.slots.insert(i64::from(unit.id), unit.lists);
            self.slots.retain(|&id, _| {
                (0..16).any(|i| self.dpb.get(i).is_some_and(|p| p.frame.pts == id))
            });
        }
        Ok(map)
    }

    fn resolve(&self, list: &[Option<u32>], sps: &Sps) -> H264CodecResult<Vec<usize>> {
        list.iter()
            .map(|id| {
                let id = id.ok_or_else(|| invalid("missing AVC reference slot"))?;
                (0..16)
                    .find(|&index| {
                        self.dpb.get(index).is_some_and(|pic| {
                            pic.frame.pts == i64::from(id)
                                && pic.frame.width == sps.coded_width()
                                && pic.frame.height == sps.coded_height()
                        })
                    })
                    .ok_or_else(|| invalid("missing or incompatible AVC reference picture"))
            })
            .collect()
    }
}

// H.264 8.4.1.2.3. A temporal direct block must use the same reference
// picture as its collocated block. Identical pixels alone cannot prove this.
fn check_temporal_direct(
    state: &PictureState,
    infer_8x8: bool,
    collocated: [&[i8]; 2],
    slots: &[Vec<Option<u32>>; 2],
    l0: &[Option<u32>],
) -> H264CodecResult<()> {
    let stride = state.mb_w * 4;
    let align = |v: usize| {
        if infer_8x8 {
            v / 4 * 4 + v % 4 / 2 * 3
        } else {
            v
        }
    };
    for (i, &direct) in state.b4_is_direct.iter().enumerate() {
        if !direct {
            continue;
        }
        let j = align(i / stride) * stride + align(i % stride);
        let refs = collocated.map(|indices| indices[j]);
        let expected = if let Some(list) = refs.iter().position(|&r| r >= 0) {
            let id = slots[list]
                .get(refs[list] as usize)
                .copied()
                .flatten()
                .ok_or_else(|| invalid("missing AVC collocated reference slot"))?;
            l0.iter().position(|&slot| slot == Some(id))
        } else {
            // Collocated intra uses slot zero for both lists.
            Some(0)
        };
        if expected.is_none()
            || expected != usize::try_from(state.ref_idx_l0[i]).ok()
            || state.ref_idx_l1[i] != 0
        {
            return Err(invalid(
                "AVC temporal direct reference does not match the picture index",
            ));
        }
    }
    Ok(())
}

impl Preview<'_> {
    fn valid_layout(&self, width: u32, height: u32) -> bool {
        if (self.width, self.height) != (width, height) {
            return false;
        }
        self.planes
            .iter()
            .zip(self.strides)
            .enumerate()
            .all(|(i, (plane, stride))| {
                let div = if i == 0 { 1 } else { 2 };
                let w = width as usize / div;
                let h = height as usize / div;
                // Only the visible pixels are required in the final row.
                w != 0
                    && h != 0
                    && stride >= w
                    && plane.len() >= w
                    && (plane.len() - w) / stride >= h - 1
            })
    }

    fn matches(&self, frame: &FrameBuf, crop: BlockRect) -> bool {
        [&frame.y, &frame.u, &frame.v]
            .into_iter()
            .enumerate()
            .all(|(c, plane)| {
                let div = if c == 0 { 1 } else { 2 };
                let stride = frame.coded_width / div;
                let w = crop.width as usize / div;
                let h = crop.height as usize / div;
                let start = crop.y as usize / div * stride + crop.x as usize / div;
                let pitch = self.strides[c];
                self.planes[c]
                    .chunks(pitch)
                    .take(h)
                    .enumerate()
                    .all(|(row, expected)| {
                        let offset = start + row * stride;
                        plane.get(offset..offset + w) == Some(&expected[..w])
                    })
            })
    }
}

/// One 16×16 macroblock and the motion sampled at the queried 4×4 location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcBlock {
    pub rect: BlockRect,
    pub address: u32,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub cabac: bool,
    pub cbp: Option<u8>,
    pub transform_8x8: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Macroblock {
    qp_y: i8,
    mode: Prediction,
    cbp: Option<u8>,
    transform_8x8: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Motion {
    indices: [i8; 2],
    vectors: [[i16; 2]; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvcBlockMap {
    crop: BlockRect,
    stride: usize,
    slice_qp_y: i8,
    cabac: bool,
    mbs: Box<[Macroblock]>,
    motion: Box<[Motion]>,
}

fn is_pcm(state: &PictureState, address: usize, cabac: bool) -> bool {
    if cabac {
        return state.mb_is_pcm[address];
    }
    // In the CAVLC decoder PCM sets TotalCoeff to 16 for context prediction
    // without decoding any transform coefficients. A regular QP 0 block with
    // all 16 coefficients set also sets has_nz_coeff.
    if !state.mb_is_intra[address] || state.mb_qp[address] != 0 {
        return false;
    }
    let stride = state.mb_w * 4;
    let start = address / state.mb_w * 4 * stride + address % state.mb_w * 4;
    (0..16).all(|i| {
        let j = start + i / 4 * stride + i % 4;
        state.nz_luma[j] == 16 && !state.deblock_info[j].has_nz_coeff
    })
}

impl AvcBlockMap {
    fn capture(
        state: &PictureState,
        crop: BlockRect,
        sh: &SliceHeader,
        cabac: bool,
        pocs: [Vec<Option<i32>>; 2],
    ) -> H264CodecResult<Self> {
        let mbs = state
            .mb_qp
            .iter()
            .enumerate()
            .map(|(i, &qp)| {
                let mode = if is_pcm(state, i, cabac) {
                    Prediction::Pcm
                } else if state.mb_is_intra[i] {
                    Prediction::Intra
                } else if state.mb_skip[i] {
                    Prediction::Skip
                } else if state.mb_is_direct[i] {
                    Prediction::Direct
                } else {
                    Prediction::Inter
                };
                // The CAVLC decoder does not export the CBP or transform flag.
                let cbp = (cabac && mode != Prediction::Pcm).then_some(state.mb_cbp[i]);
                Macroblock {
                    qp_y: qp as i8,
                    mode,
                    cbp,
                    transform_8x8: cbp
                        .filter(|v| v & 15 != 0 || state.mb_is_i_nxn[i])
                        .map(|_| state.mb_transform_8x8[i]),
                }
            })
            .collect::<Box<[_]>>();
        let mut motion = Vec::new();
        if sh.slice_type != SliceType::I {
            motion.reserve(state.mv_l0.len());
            for i in 0..state.mv_l0.len() {
                let indices = [state.ref_idx_l0[i], state.ref_idx_l1[i]];
                let targets = [state.ref_poc_l0[i], state.ref_poc_l1[i]];
                let addr = (i / (state.mb_w * 4) / 4) * state.mb_w + (i % (state.mb_w * 4)) / 4;
                if state.mb_is_intra[addr] != (indices == [-1; 2]) {
                    return Err(invalid("inconsistent AVC prediction mode"));
                }
                for (list, &idx) in indices.iter().enumerate() {
                    if idx == -1 {
                        continue;
                    }
                    if targets[list].is_none()
                        || pocs[list].get(idx as usize) != Some(&targets[list])
                    {
                        return Err(invalid("AVC motion does not match the indexed reference"));
                    }
                }
                motion.push(Motion {
                    indices,
                    vectors: [state.mv_l0[i], state.mv_l1[i]],
                });
            }
        }
        Ok(Self {
            crop,
            stride: state.mb_w,
            slice_qp_y: sh.slice_qp_y as i8,
            cabac,
            mbs,
            motion: motion.into_boxed_slice(),
        })
    }

    pub fn at(&self, x: u32, y: u32) -> Option<AvcBlock> {
        if x >= self.crop.width || y >= self.crop.height {
            return None;
        }
        let (x, y) = (x + self.crop.x, y + self.crop.y);
        let address = (y / 16) as usize * self.stride + (x / 16) as usize;
        let mb = &self.mbs[address];
        let left = x / 16 * 16;
        let top = y / 16 * 16;
        let x0 = left.saturating_sub(self.crop.x);
        let y0 = top.saturating_sub(self.crop.y);
        let rect = BlockRect {
            x: x0,
            y: y0,
            width: (left + 16 - self.crop.x).min(self.crop.width) - x0,
            height: (top + 16 - self.crop.y).min(self.crop.height) - y0,
        };
        let motion = self
            .motion
            .get((y / 4) as usize * self.stride * 4 + (x / 4) as usize);
        Some(AvcBlock {
            rect,
            address: address as u32,
            qp_y: mb.qp_y,
            slice_qp_y: self.slice_qp_y,
            mode: mb.mode,
            cabac: self.cabac,
            cbp: mb.cbp,
            transform_8x8: mb.transform_8x8,
            motion: std::array::from_fn(|list| {
                let m = motion?;
                let ref_idx = u8::try_from(m.indices[list]).ok()?;
                let [dx, dy] = m.vectors[list];
                Some(MotionVector { dx, dy, ref_idx })
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_layout_requires_visible_pixels_but_not_final_row_padding() {
        let mut preview = Preview {
            width: 4,
            height: 4,
            planes: [&[0; 22], &[0; 5], &[0; 5]],
            strides: [6, 3, 3],
        };
        assert!(preview.valid_layout(4, 4));
        assert!(!preview.valid_layout(4, 8));
        for stride in [0, 1, usize::MAX] {
            preview.strides[2] = stride;
            assert!(!preview.valid_layout(4, 4));
        }
        preview.strides[2] = 3;
        preview.planes[2] = &[0; 4];
        assert!(!preview.valid_layout(4, 4));
    }

    #[test]
    fn temporal_direct_cannot_substitute_the_first_reference() {
        let mut state = PictureState::new(1, 1, 24);
        // Top right 8x8 uses the top right collocated 4x4 cell (index 3).
        state.b4_is_direct[6] = true;
        state.ref_idx_l0[6] = 0;
        state.ref_idx_l1[6] = 0;
        let mut col = [-1; 16];
        col[3] = 0;
        let refs: [&[i8]; 2] = [&col, &[-1; 16]];
        let slots = [vec![Some(42)], vec![]];
        assert!(check_temporal_direct(&state, true, refs, &slots, &[Some(99)]).is_err());
        assert!(check_temporal_direct(&state, true, refs, &slots, &[Some(99), Some(42)]).is_err());
        state.ref_idx_l0[6] = 1;
        check_temporal_direct(&state, true, refs, &slots, &[Some(99), Some(42)]).unwrap();
    }

    #[test]
    fn cavlc_pcm_is_distinct_from_qp_zero_with_coded_coefficients() {
        let mut state = PictureState::new(2, 2, 0);
        state.mb_is_intra[3] = true;
        for y in 4..8 {
            state.nz_luma[y * 8 + 4..y * 8 + 8].fill(16);
        }
        assert!(is_pcm(&state, 3, false));
        assert!(!is_pcm(&state, 3, true));
        state.deblock_info[63].has_nz_coeff = true;
        assert!(!is_pcm(&state, 3, false));
    }
}
