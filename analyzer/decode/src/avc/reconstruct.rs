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

use analyzer_core::{AnalyzerError, FrameId, ReferenceError, model::BlockRect};
use codec_h264::{
    errors::H264CodecError, slice::AvcParameterSets, sps::chroma_format_idc::ChromaFormatIdc,
};
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use super::AvcBlockMap;
use crate::BlockError;

#[with_context]
#[derive(Debug, thiserror::Error)]
#[error("{}", self.summary())]
pub(super) enum ReconstructionError {
    #[context(from = H264CodecError, diagnostic)]
    Header,
    #[context(from = h264r_common::error::Error)]
    Backend,
    #[context(from = AnalyzerError, diagnostic)]
    Source,
    #[context(from = ReferenceError, diagnostic)]
    Index,
    SliceCount(usize),
    Invalid(&'static str),
}

impl ReconstructionError {
    fn summary(&self) -> &'static str {
        match self {
            Self::Header(_) => "Invalid AVC slice header",
            Self::Backend(_) => "AVC macroblock decoding failed",
            Self::Source(_) => "AVC slice data unavailable",
            Self::Index(_) => "AVC reference index unavailable",
            Self::SliceCount(_) => "AVC block inspection requires one slice per picture",
            Self::Invalid(message) => message,
        }
    }

    #[track_caller]
    pub(super) fn at_frame(self, id: FrameId, stage: &'static str) -> BlockError {
        BlockError::new(id, stage, self.summary(), self)
    }
}

impl Diagnostic for ReconstructionError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Header(error) => error.diagnostic_or("avc.block_header"),
            Self::Backend(_) => reason!("avc.block_backend"),
            Self::Source(error) => error.diagnostic_or("avc.block_source"),
            Self::Index(error) => error.diagnostic_or("avc.block_index"),
            Self::SliceCount(count) => reason!("avc.block_slice_count", count = *count),
            Self::Invalid(_) => reason!("avc.block_invalid"),
        })
    }
}

use ReconstructionError::Invalid;

type ReconstructionResult<T> = Result<T, ReconstructionError>;

/// An indexed picture. IDs are opaque, including in streams with repeated POCs.
pub(super) struct AccessUnit<'a> {
    pub id: u32,
    /// Before reference marking, which can reset the retained POC to zero.
    pub prediction_poc: i64,
    pub parameters: &'a AvcParameterSets,
    pub nal: &'a [u8],
    pub lists: [Vec<Option<u32>>; 2],
}

/// Borrow the primary decoder's visible I420 planes, including row padding.
/// Checking a replayed reference does not require a second preview copy.
pub(super) struct Preview<'a> {
    pub width: u32,
    pub height: u32,
    pub planes: [&'a [u8]; 3],
    pub strides: [usize; 3],
}

#[derive(Default)]
pub(super) struct Reconstructor {
    dpb: Dpb,
    // Preserve picture identity for temporal direct prediction. The backend
    // retains only POCs and may fall back to slot zero on a failed lookup.
    slots: BTreeMap<i64, ReferenceInfo>,
}

pub(super) struct ReferenceInfo {
    pub lists: [Vec<Option<u32>>; 2],
    pub crop: BlockRect,
}

struct ParsedSlice<'a> {
    sps: Sps,
    pps: Pps,
    sh: SliceHeader,
    reader: BitReader<'a>,
}

impl<'a> ParsedSlice<'a> {
    fn parse(unit: &AccessUnit<'_>, nal: &'a NalUnit) -> ReconstructionResult<Self> {
        let (indexed, sequence) = unit.parameters.parse_slice(unit.nal)?;
        if !sequence.frame_mbs_only()
            || sequence.get_bit_depth_luma_minus8().unwrap_or(0) != 0
            || sequence.get_bit_depth_chroma_minus8().unwrap_or(0) != 0
            || sequence
                .get_chroma_format_idc()
                .is_some_and(|c| c != ChromaFormatIdc::Chroma420)
        {
            return Err(Invalid("AVC blocks require progressive 8-bit 4:2:0"));
        }
        // Bound coded dimensions before allocating any picture-sized arrays,
        // independently of the crop or the capacity advertised by the SPS.
        let cols = sequence.pic_width_in_mbs_minus1.saturating_add(1);
        let rows = sequence.pic_height_in_map_units_minus1.saturating_add(1);
        if cols.saturating_mul(rows) > 139_264 || sequence.max_num_ref_frames > 16 {
            return Err(Invalid("AVC picture exceeds decoder limits"));
        }
        let (sps, pps) = unit
            .parameters
            .decoder_ebsp(indexed.pic_parameter_set_id)
            .ok_or(Invalid("missing AVC parameter sets"))?;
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
            return Err(Invalid("AVC slice disagrees with the picture index"));
        }
        // This backend only publishes one list for a skipped CAVLC B block.
        // Never infer bi-prediction or manufacture a second reference.
        if !pps.entropy_coding_mode_flag && sh.slice_type == SliceType::B {
            return Err(Invalid("CAVLC B-slice motion is unavailable"));
        }
        // The CAVLC inter path does not consume transform_size_8x8_flag.
        if !pps.entropy_coding_mode_flag
            && sh.slice_type == SliceType::P
            && pps.transform_8x8_mode_flag
        {
            return Err(Invalid(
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
    pub(super) fn decode(
        &mut self,
        unit: AccessUnit<'_>,
        preview: Preview<'_>,
        capture_map: bool,
        capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
    ) -> ReconstructionResult<Option<AvcBlockMap>> {
        let tracing = capture.is_some();
        let nal = NalUnit::parse(unit.nal)?;
        let ParsedSlice {
            sps,
            pps,
            sh,
            mut reader,
        } = ParsedSlice::parse(&unit, &nal)?;
        if !preview.valid_layout(sps.display_width(), sps.display_height()) {
            return Err(Invalid("AVC preview layout disagrees with the SPS"));
        }
        let poc =
            i32::try_from(unit.prediction_poc).map_err(|_| Invalid("AVC POC out of range"))?;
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
        let mut probe = capture.map(|capture| {
            super::trace::Probe::new(capture, pps.entropy_coding_mode_flag, &self.slots)
        });
        if pps.entropy_coding_mode_flag {
            while !reader.is_byte_aligned() {
                if !reader.read_bit("cabac_alignment_one_bit")? {
                    return Err(Invalid("invalid CABAC alignment"));
                }
            }
            let mut decoder = CabacDecoder::new(
                reader.remaining_aligned_bytes("cabac_slice_data")?,
                sh.slice_type.to_code() as u8,
                sh.cabac_init_idc,
                sh.slice_qp_y,
            )?;
            if let Some(probe) = probe.as_mut() {
                super::trace::cabac_mb::decode_cabac_slice(
                    &mut decoder,
                    &sps,
                    &pps,
                    &sh,
                    &self.dpb,
                    &l0,
                    &l1,
                    &mut frame,
                    &mut super::trace::mb::PictureState {
                        inner: &mut state,
                        probe,
                    },
                )?;
            } else {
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
            }
        } else {
            if let Some(probe) = probe.as_mut() {
                super::trace::mb::decode_cavlc_slice(
                    &mut reader,
                    &sps,
                    &pps,
                    &sh,
                    &self.dpb,
                    &l0,
                    &l1,
                    &mut frame,
                    &mut super::trace::mb::PictureState {
                        inner: &mut state,
                        probe,
                    },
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
            }
            if reader.more_rbsp_data() || !reader.read_bit("rbsp_stop_one_bit")? {
                return Err(Invalid("invalid CAVLC slice ending"));
            }
        }
        // Every decoded macroblock, including skips and PCM, overwrites the
        // sentinel. An early end_of_slice_flag must never yield default cells.
        if state.mb_qp.iter().any(|&qp| qp > 51) {
            return Err(Invalid("incomplete AVC macroblock coverage"));
        }
        if sh.slice_type == SliceType::B
            && !sh.direct_spatial_mv_pred_flag
            && state.b4_is_direct.contains(&true)
        {
            let col = l1
                .first()
                .and_then(|&i| self.dpb.get(i))
                .ok_or(Invalid("missing AVC collocated reference"))?;
            let slots = self
                .slots
                .get(&col.frame.pts)
                .ok_or(Invalid("missing AVC collocated reference lists"))?;
            check_temporal_direct(
                &state,
                sps.direct_8x8_inference_flag,
                [&col.ref_idx_l0, &col.ref_idx_l1],
                &slots.lists,
                &unit.lists[0],
            )?;
        }
        if let Some(probe) = probe.as_mut() {
            if cancelled() {
                return Err(Invalid("AVC seek cancelled"));
            }
            probe.pre_filter(&frame, &state);
            super::deblock::observe(&mut frame, &state, &pps, &sh, &mut probe.capture.inputs);
        } else {
            deblock_picture(&mut frame, &state, &pps, &sh);
        }
        if let Some(mut probe) = probe {
            probe.deblocked(&frame, &sh);
            probe.finish(&sh, &pps, &state, &self.dpb, [&l0, &l1]);
        }
        let crop = BlockRect {
            x: sps.crop.left,
            y: sps.crop.top,
            width: sps.display_width(),
            height: sps.display_height(),
        };
        if !preview.matches(&frame, crop) {
            return Err(Invalid("AVC block reconstruction differs from the preview"));
        }
        let map = if capture_map {
            let pocs = [&l0, &l1].map(|refs| {
                refs.iter()
                    .map(|&i| self.dpb.get(i).map(|pic| pic.poc))
                    .collect::<Vec<_>>()
            });
            Some(AvcBlockMap::capture(&mut state, crop, &sh, &pps, pocs).map_err(Invalid)?)
        } else {
            None
        };
        // A probe reads the pre-picture DPB. Keeping it unchanged lets the
        // next probe of this same picture rerun just its selected slice.
        if !tracing && sh.nal_ref_idc != 0 {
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
                return Err(Invalid("AVC reference buffer exceeded 16 pictures"));
            }
            self.slots.insert(
                i64::from(unit.id),
                ReferenceInfo {
                    lists: unit.lists,
                    crop,
                },
            );
            self.slots.retain(|&id, _| {
                (0..16).any(|i| self.dpb.get(i).is_some_and(|p| p.frame.pts == id))
            });
        }
        Ok(map)
    }

    fn resolve(&self, list: &[Option<u32>], sps: &Sps) -> ReconstructionResult<Vec<usize>> {
        list.iter()
            .map(|id| {
                let id = id.ok_or(Invalid("missing AVC reference slot"))?;
                (0..16)
                    .find(|&index| {
                        self.dpb.get(index).is_some_and(|pic| {
                            pic.frame.pts == i64::from(id)
                                && pic.frame.width == sps.coded_width()
                                && pic.frame.height == sps.coded_height()
                        })
                    })
                    .ok_or(Invalid("missing or incompatible AVC reference picture"))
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
) -> ReconstructionResult<()> {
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
                .ok_or(Invalid("missing AVC collocated reference slot"))?;
            l0.iter().position(|&slot| slot == Some(id))
        } else {
            // Collocated intra uses slot zero for both lists.
            Some(0)
        };
        if expected.is_none()
            || expected != usize::try_from(state.ref_idx_l0[i]).ok()
            || state.ref_idx_l1[i] != 0
        {
            return Err(Invalid(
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

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, ByteSource, FrameKind};
    use analyzer_inputs::DecoderParameters;
    use tokio_util::bytes::Bytes;
    use yams_diagnostics::{DiagnosticReport, Value, find_source};

    use super::*;

    fn session(stream: &'static [u8]) -> AnalysisSession {
        let source = ByteSource::from_bytes("sample.h264", Bytes::from_static(stream));
        analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::AVC_ANNEX_B).unwrap()
    }

    #[test]
    fn reconstruction_preserves_typed_causes_without_printing_untrusted_messages() {
        use h264r_common::error::Error as BackendError;

        let header =
            ReconstructionError::from(H264CodecError::SyntaxError("private-header".into()))
                .at_frame(FrameId(17), "reference");
        let backend = ReconstructionError::from(BackendError::InvalidSyntax {
            field: "private-field",
            reason: "private-backend",
        })
        .at_frame(FrameId(17), "reference");
        let range = ReconstructionError::from(AnalyzerError::InvalidRange("private-range".into()))
            .at_frame(FrameId(17), "reference");
        assert!(matches!(
            find_source::<H264CodecError>(&header),
            Some(H264CodecError::SyntaxError(message)) if message == "private-header"
        ));
        assert!(matches!(
            find_source::<BackendError>(&backend),
            Some(BackendError::InvalidSyntax {
                reason: "private-backend",
                ..
            })
        ));
        assert!(find_source::<AnalyzerError>(&range).is_some());

        for (failure, code, variant) in [
            (header, "h264.syntax", "ReconstructionError::Header"),
            (backend, "avc.block_backend", "ReconstructionError::Backend"),
            (
                range,
                "analyzer.invalid_range",
                "ReconstructionError::Source",
            ),
        ] {
            let report = DiagnosticReport::capture(&failure);
            assert_eq!(report.code(), code);
            let outer = &report.frames()[0];
            assert_eq!(outer.operation(), "decode.blocks");
            assert_eq!(outer.fields()[0].value, Value::Unsigned(17));
            assert_eq!(outer.fields()[1].value, Value::Label("reference"));
            assert_eq!(report.frames()[1].variant(), Some(variant));
            assert!(
                report.frames()[1]
                    .location()
                    .file()
                    .ends_with("reconstruct.rs")
            );
            assert!(!format!("{failure} {failure:?} {report}").contains("private-"));
        }
    }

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
    fn a_missing_second_slice_cannot_seed_the_reference_buffer() {
        let session = session(include_bytes!("../../tests/avc_cavlc.h264"));
        let multi = session.frames.last().unwrap().id;
        let picture = session.picture_references(multi).unwrap();
        // The first slice is a complete RBSP, but covers just two of four MB rows.
        // Even an intermediate reference must have complete slice coverage.
        let slice = &picture.slices[0];
        let unit = session.sub_unit(slice.sub_unit_id).unwrap();
        let partial = AccessUnit {
            id: multi.0,
            prediction_poc: picture.poc,
            parameters: session.avc_decoder_parameters(multi).unwrap(),
            nal: session.source.slice(unit.byte_range.clone()).unwrap(),
            lists: Default::default(),
        };
        let preview = Preview {
            width: 64,
            height: 64,
            planes: [&[80; 4096], &[128; 1024], &[128; 1024]],
            strides: [64, 32, 32],
        };
        let error = Reconstructor::default()
            .decode(partial, preview, false, None, || false)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("incomplete AVC macroblock coverage"),
            "{error}"
        );
    }

    #[test]
    fn a_one_sample_chroma_difference_rejects_a_replayed_reference() {
        let session = session(include_bytes!("../../tests/avc_cabac.h264"));
        let idr = session
            .frames
            .iter()
            .find(|frame| frame.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let picture = session.picture_references(idr).unwrap();
        let unit = session.sub_unit(picture.slices[0].sub_unit_id).unwrap();
        let input = || AccessUnit {
            id: idr.0,
            prediction_poc: picture.poc,
            parameters: session.avc_decoder_parameters(idr).unwrap(),
            nal: session.source.slice(unit.byte_range.clone()).unwrap(),
            lists: Default::default(),
        };
        // A cropped 62×46 IDR. Padding is unrelated to the visible image.
        let mut chroma = [128; 32 * 23];
        chroma[31] = 0;
        let mut decoder = Reconstructor::default();
        for mismatch in [true, false] {
            chroma[22 * 32 + 30] = if mismatch { 127 } else { 128 };
            let preview = Preview {
                width: 62,
                height: 46,
                strides: [64, 32, 32],
                planes: [&[16; 64 * 46], &[128; 32 * 23], &chroma],
            };
            let result = decoder.decode(input(), preview, false, None, || false);
            if mismatch {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("differs from the preview")
                );
            } else {
                assert_eq!(result.unwrap(), None);
            }
        }
    }
}
