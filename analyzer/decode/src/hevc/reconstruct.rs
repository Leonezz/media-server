//! Base-layer pixel and coding-block reconstruction from an indexed
//! access unit. The picture tracker owns POC, reference marking and list order.
//! Decode each segment once and capture its actual 4×4 prediction state before
//! reducing the motion field to the 16×16 samples needed for future TMVP.

use std::{collections::HashMap, sync::Arc};

use rusty_h265::{
    DEFAULT_MAX_LUMA_SAMPLES, Error, Picture,
    bits::BitReader,
    ctu::{Ablate, ScalingFactors, SliceDecoder, SliceInputs},
    decoder::{CurrentPicture, FilterScratch, RefLists, RefPic},
    filters::apply_in_loop_filters,
    nal::{NalHeader, unescape},
    pic::PicState,
    ps::{TileLayout, parse_pps, parse_sps},
    slice::parse_slice_header,
};
use tokio_util::bytes::Bytes;

use codec_hevc::{
    picture::{Reference, ReferenceTarget},
    slice::DecoderParameterSets,
};

use super::HevcBlockMap;
use crate::errors::VideoIssue;

/// Unframed VCL NAL and the active L0/L1 picture IDs from the same segment.
pub(super) struct CodedSegment {
    pub nal: Bytes,
    pub lists: [Vec<u32>; 2],
}

pub(super) struct AccessUnit<'a> {
    pub id: u32,
    pub poc: i64,
    pub parameters: DecoderParameterSets<'a>,
    pub rps: Vec<Reference>,
    pub segments: Vec<CodedSegment>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Output {
    ReferenceOnly,
    Preview,
    Inspect,
}

/// Cropped 8-bit 4:2:0 planes. Block coordinates use the same visible origin.
pub(super) struct Preview {
    pub width: u32,
    pub height: u32,
    pub bit_depth: u8,
    pub planes: [Vec<u8>; 3],
    pub blocks: Option<HevcBlockMap>,
}

/// One replay cursor. Only pictures retained by the indexed RPS survive
/// between access units. The block map never retains the DPB or source bytes.
#[derive(Default)]
pub(super) struct Reconstructor {
    dpb: HashMap<u32, Arc<Picture>>,
    scratch: FilterScratch,
}

impl Reconstructor {
    pub(super) fn decode(
        &mut self,
        unit: AccessUnit<'_>,
        output: Output,
        mut capture: Option<&mut crate::prediction::Capture>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<Option<Preview>, VideoIssue> {
        let mut cur = begin_picture(&unit)?;
        let mut next_ts = 0;
        for segment in &unit.segments {
            if cancelled() {
                return Err(VideoIssue::Cancelled);
            }
            let [l0, l1] = &segment.lists;
            let refs = RefLists {
                l0: self.resolve(l0, &unit.rps, &cur)?,
                l1: self.resolve(l1, &unit.rps, &cur)?,
            };
            let selected = capture
                .as_deref_mut()
                .filter(|p| p.slice == cur.headers.len());
            decode_segment(&mut cur, segment, refs, &mut next_ts, selected)?;
        }
        if next_ts != cur.tiles.ts_to_rs.len() {
            return Err(VideoIssue::MissingCtu(cur.tiles.ts_to_rs[next_ts]));
        }
        if cancelled() {
            return Err(VideoIssue::Cancelled);
        }

        if let Some(capture) = capture {
            super::trace::filter_picture(&mut cur, &mut self.scratch, capture, &mut cancelled)?;
            // Keep the pre-picture DPB intact. The caller parks the cursor
            // before this AU, never after an uncommitted reference picture.
            return Ok(Some(preview(&cur, output)?));
        }
        apply_in_loop_filters(&mut cur, &mut self.scratch);
        let preview = if output == Output::ReferenceOnly {
            None
        } else {
            Some(preview(&cur, output)?)
        };
        // HEVC §8.5.3.2.9 uses the collocated motion at each 16×16 origin.
        let st = &cur.state;
        cur.pic.motion16_w = st.width.div_ceil(16);
        cur.pic
            .motion16
            .reserve(cur.pic.motion16_w * st.height.div_ceil(16));
        for y in (0..st.height).step_by(16) {
            for x in (0..st.width).step_by(16) {
                cur.pic.motion16.push(st.motion[st.idx4(x, y)]);
            }
        }
        self.dpb
            .retain(|&id, _| unit.rps.iter().any(|r| r.id == Some(id)));
        self.dpb.insert(unit.id, Arc::new(cur.pic));
        Ok(preview)
    }

    fn resolve(
        &self,
        ids: &[u32],
        rps: &[Reference],
        cur: &CurrentPicture,
    ) -> rusty_h265::Result<Vec<RefPic>> {
        ids.iter()
            .map(|&id| {
                let entry = rps
                    .iter()
                    .find(|r| r.used && r.id == Some(id))
                    .ok_or_else(|| Error::invalid("active reference not in current RPS"))?;
                let pic = self
                    .dpb
                    .get(&id)
                    .ok_or_else(|| Error::invalid(format!("missing reference picture #{id}")))?;
                let poc = i64::from(pic.poc);
                let matches = match entry.target {
                    ReferenceTarget::ShortTerm(p) | ReferenceTarget::LongTerm(p) => poc == p,
                    ReferenceTarget::LongTermLsb(lsb) => {
                        poc.rem_euclid(1i64 << cur.sps.log2_max_poc_lsb) == i64::from(lsb)
                    }
                };
                if !matches
                    || pic.width() != cur.pic.width()
                    || pic.height() != cur.pic.height()
                    || pic.bit_depth_luma != cur.pic.bit_depth_luma
                {
                    return Err(Error::invalid(
                        "reference picture does not match the active sequence",
                    ));
                }
                Ok(RefPic {
                    pic: Arc::clone(pic),
                    poc: pic.poc,
                    is_long_term: !matches!(entry.target, ReferenceTarget::ShortTerm(_)),
                })
            })
            .collect()
    }
}

fn header(segment: &CodedSegment) -> rusty_h265::Result<NalHeader> {
    NalHeader::parse(&segment.nal)
        .filter(|h| h.layer_id == 0 && h.nal_type.is_vcl())
        .ok_or_else(|| Error::invalid("expected a base-layer VCL NAL"))
}

fn begin_picture(unit: &AccessUnit<'_>) -> rusty_h265::Result<CurrentPicture> {
    let nal = header(
        unit.segments
            .first()
            .ok_or_else(|| Error::invalid("missing slice"))?,
    )?;
    let poc = i32::try_from(unit.poc).map_err(|_| Error::invalid("POC out of range"))?;
    let params = &unit.parameters;
    let sps = Arc::new(parse_sps(&params.sps.rbsp_payload())?);
    let pps = Arc::new(parse_pps(&params.pps.rbsp_payload())?);
    // The low-level slice interface leaves activation and resource limits to
    // the caller. Check both before creating tile maps, sample planes or CTUs.
    if !analyzer_inputs::model::supports_hevc_preview_format(
        sps.chroma_format_idc,
        sps.bit_depth_luma,
        sps.bit_depth_chroma,
    ) {
        return Err(Error::unsupported(
            "preview requires 4:2:0 with 8, 10 or 12 bits per component",
        ));
    }
    if !matches!(sps.ptl.profile(), 0..=5)
        || !pps.is_v1_only()
        || sps.multilayer_extension
        || sps.ext_3d
        || sps.scc_extension
        || sps.rext.extended_precision_processing
        || sps.rext.cabac_bypass_alignment
    {
        return Err(Error::unsupported("unsupported HEVC profile or extension"));
    }
    let (width, height) = sps.output_size();
    if pps.sps_id != sps.id
        || sps.log2_max_poc_lsb as u32 != params.poc_lsb_bits
        || sps.bit_depth_luma != params.sequence.bit_depth_luma.get()
        || width != params.sequence.cropped_width()
        || height != params.sequence.cropped_height()
        || pps.log2_sao_offset_scale_luma > sps.bit_depth_luma.saturating_sub(10)
        || pps.log2_sao_offset_scale_chroma > sps.bit_depth_chroma.saturating_sub(10)
        || pps.diff_cu_qp_delta_depth > sps.log2_ctb_size - sps.log2_min_cb_size
    {
        return Err(Error::invalid("inconsistent parameter sets"));
    }
    if u64::from(sps.width) * u64::from(sps.height) > DEFAULT_MAX_LUMA_SAMPLES
        || unit.rps.len() > 16
        || unit.segments.len() > usize::from(u16::MAX)
        || unit.segments.len() > sps.pic_size_in_ctbs as usize
    {
        return Err(Error::invalid("HEVC picture exceeds decoder limits"));
    }
    let tiles = Arc::new(TileLayout::new(&sps, &pps)?);
    let state = PicState::new(&sps, &tiles);
    let mut pic = Picture::new(
        sps.width as usize,
        sps.height as usize,
        1,
        sps.bit_depth_luma,
        sps.bit_depth_chroma,
    );
    pic.crop = (
        (2 * sps.conf_win[0]) as usize,
        (2 * sps.conf_win[2]) as usize,
        width as usize,
        height as usize,
    );
    pic.poc = poc;
    let scaling = if sps.scaling_list_enabled {
        pps.scaling_list
            .as_ref()
            .or(sps.scaling_list.as_ref())
            .map(ScalingFactors::new)
    } else {
        None
    };
    Ok(CurrentPicture {
        pic,
        poc,
        sps,
        pps,
        tiles,
        state,
        scaling,
        nal_type: nal.nal_type,
        temporal_id: nal.temporal_id,
        output_flag: true,
        pts: None,
        last_indep_header: None,
        ref_lists: Vec::new(),
        slice_segments: 0,
        num_refs: unit.rps.iter().filter(|r| r.used).count(),
        errored: false,
        store: Default::default(),
        headers: Vec::new(),
        slice_addr_rs: 0,
        expected_hash: None,
    })
}

fn decode_segment(
    cur: &mut CurrentPicture,
    segment: &CodedSegment,
    refs: RefLists,
    next_ts: &mut usize,
    capture: Option<&mut crate::prediction::Capture>,
) -> rusty_h265::Result<()> {
    let nal = header(segment)?;
    let rbsp = unescape(&segment.nal[2..]);
    let sh = parse_slice_header(
        &mut BitReader::new(&rbsp.data),
        &nal,
        &|id| (id == cur.pps.id).then_some((&cur.sps, &cur.pps)),
        cur.last_indep_header.as_ref(),
    )?;
    let poc_lsb = cur.poc.rem_euclid(1 << cur.sps.log2_max_poc_lsb) as u32;
    if nal.nal_type != cur.nal_type
        || nal.temporal_id != cur.temporal_id
        || sh.first_slice_segment_in_pic != cur.headers.is_empty()
        || sh.poc_lsb != poc_lsb
        || refs.l0.len() != usize::from(sh.num_ref_idx_l0_active)
        || refs.l1.len() != usize::from(sh.num_ref_idx_l1_active)
    {
        return Err(Error::invalid(
            "slice does not match indexed picture or reference lists",
        ));
    }
    // Segment addresses use raster order, but CABAC advances in tile-scan
    // order. Reject gaps and overlaps before a later slice overwrites any CTU.
    if cur.tiles.ts_to_rs.get(*next_ts) != Some(&sh.segment_address) {
        return Err(Error::invalid(
            "missing CTU or overlapping HEVC slice segments",
        ));
    }
    if !sh.dependent_slice_segment {
        cur.slice_addr_rs = sh.segment_address as i32;
        cur.last_indep_header = Some(sh.clone());
    }
    let inputs = SliceInputs {
        sps: &cur.sps,
        pps: &cur.pps,
        sh: &sh,
        tiles: &cur.tiles,
        pic: &mut cur.pic,
        st: &mut cur.state,
        store: &mut cur.store,
        rbsp: &rbsp,
        scaling: cur.scaling.as_ref(),
        refs: &refs,
        poc: cur.poc,
        ablate: Ablate::default(),
        slice_addr_rs: cur.slice_addr_rs,
        slice_idx: cur.headers.len() as u16,
    };
    let range = cur.sps.range_extension || cur.pps.range_extension;
    if let Some(capture) = capture {
        super::trace::decode(inputs, range, capture)?;
    } else if range {
        SliceDecoder::<true>::new(inputs)?.decode()?;
    } else {
        SliceDecoder::<false>::new(inputs)?.decode()?;
    }
    cur.headers.push(sh);
    cur.ref_lists.push(refs);
    cur.slice_segments += 1;
    while let Some(&rs) = cur.tiles.ts_to_rs.get(*next_ts) {
        if !cur.state.ctb_done[rs as usize] {
            break;
        }
        *next_ts += 1;
    }
    Ok(())
}

fn preview(cur: &CurrentPicture, output: Output) -> Result<Preview, VideoIssue> {
    // Reject inconsistent block metadata before copying or publishing the picture.
    let blocks = (output == Output::Inspect)
        .then(|| HevcBlockMap::from_picture(cur))
        .transpose()?;
    let (left, top, width, height) = cur.pic.crop;
    let bit_depth = cur.pic.bit_depth_luma;
    let planes = std::array::from_fn(|c| {
        let shift = usize::from(c != 0);
        let (x, y, w, h) = (left >> shift, top >> shift, width >> shift, height >> shift);
        let mut data = Vec::with_capacity(w * h);
        for row in y..y + h {
            data.extend(
                cur.pic.planes[c].row(row)[x..x + w]
                    .iter()
                    .map(|v| (v >> (bit_depth - 8)) as u8),
            );
        }
        data
    });
    Ok(Preview {
        width: width as u32,
        height: height as u32,
        bit_depth,
        planes,
        blocks,
    })
}

#[cfg(test)]
mod tests {
    use std::num::TryFromIntError;

    use analyzer_core::{ByteSource, FrameId, FrameKind};
    use rusty_h265::pic::{PRED_INTER, PRED_NONE};
    use yams_diagnostics::{DiagnosticReport, find_source};

    use super::*;
    use crate::{
        FrameError,
        hevc::{HevcBlockError, access_unit, permanent_failure},
    };

    // Start with an actual two-slice IDR. Inject inconsistent decoder metadata
    // only after both segments have been reconstructed successfully.
    fn picture() -> (FrameId, CurrentPicture) {
        let bytes = Bytes::from_static(include_bytes!("../../tests/open_gop.h265"));
        let source = ByteSource::from_bytes("private.h265", bytes);
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let unit = access_unit(&session, id, session.picture_references(id).unwrap()).unwrap();
        let mut cur = begin_picture(&unit).unwrap();
        let mut next_ts = 0;
        for segment in &unit.segments {
            decode_segment(&mut cur, segment, RefLists::default(), &mut next_ts, None).unwrap();
        }
        assert_eq!(next_ts, cur.tiles.ts_to_rs.len());
        let blocks = preview(&cur, Output::Inspect).unwrap().blocks.unwrap();
        let block = blocks.at(0, 32).unwrap();
        assert_eq!((block.ctu_address, block.slice_index), (3, 1));
        (id, cur)
    }

    fn rejected(cur: &CurrentPicture, id: FrameId, code: &str) -> FrameError {
        let Err(issue) = preview(cur, Output::Inspect) else {
            panic!("published a picture with inconsistent HEVC blocks");
        };
        assert!(matches!(issue, VideoIssue::HevcBlocks(_)));
        assert!(permanent_failure(&issue));
        let error = issue.at(id, "hevc.decode");
        assert!(find_source::<HevcBlockError>(&error).is_some());
        assert!(find_source::<Error>(&error).is_none());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), code);
        assert_eq!(report.frames()[0].operation(), "decode.video");
        assert!(report.frames()[1].location().file().ends_with("blocks.rs"));
        assert!(!report.truncated());
        let text = report.to_string();
        assert!(text.contains(&format!("frame_id={}", id.0)));
        assert!(text.contains("stage=hevc.decode"));
        assert!(text.contains("poc=0"));
        assert!(!format!("{error} {error:?} {text}").contains("private.h265"));
        error
    }

    #[test]
    fn slice_and_window_failures_reach_the_selected_picture() {
        let (id, mut cur) = picture();
        cur.headers[1].slice_qp = 256;
        let error = rejected(&cur, id, "hevc.slice_qp");
        assert!(find_source::<TryFromIntError>(&error).is_some());
        assert!(error.to_string().contains("Invalid HEVC slice QP 256"));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.frames()[1].operation(), "hevc.ctu");
        for field in ["ctu_address=3", "slice_index=1", "qp=256"] {
            assert!(report.to_string().contains(field));
        }
        cur.headers.truncate(1);
        let error = rejected(&cur, id, "hevc.missing_slice_header");
        assert!(
            DiagnosticReport::capture(&error)
                .to_string()
                .contains("headers=1")
        );

        cur.pic.crop.2 = cur.state.width + 1;
        let error = rejected(&cur, id, "hevc.conformance_window");
        let text = DiagnosticReport::capture(&error).to_string();
        assert!(text.contains("width=97"));
        assert!(text.contains("coded_width=96"));
    }

    #[test]
    fn motion_errors_identify_the_cell_and_preserve_the_index_conversion() {
        let (id, mut cur) = picture();
        let index = cur.state.idx4(0, 32);
        cur.state.cell[index].pred_mode = PRED_NONE;
        rejected(&cur, id, "hevc.undecoded_cu");
        cur.state.cell[index].pred_mode = PRED_INTER;
        cur.state.motion[index].pred_flags = 2;
        cur.state.motion[index].ref_idx[1] = -1;
        let error = rejected(&cur, id, "hevc.negative_ref_index");
        assert!(find_source::<TryFromIntError>(&error).is_some());

        cur.state.motion[index].ref_idx[1] = 0;
        rejected(&cur, id, "hevc.ref_index");
        cur.ref_lists[1].l1.push(RefPic {
            pic: Picture::new(8, 8, 1, 8, 8).into(),
            poc: 4,
            is_long_term: false,
        });
        cur.state.motion[index].ref_poc[1] = -7;
        let error = rejected(&cur, id, "hevc.reference_poc");
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.frames()[1].operation(), "hevc.cell");
        let text = report.to_string();
        for field in [
            "ctu_address=3",
            "slice_index=1",
            "list=1",
            "index=0",
            "expected_poc=4",
            "actual_poc=-7",
        ] {
            assert!(text.contains(field), "{text}");
        }
        assert!(text.contains(&format!("cell_index={index}")));
        let replay = crate::PredictionError::from(error);
        assert_eq!(DiagnosticReport::capture(&replay), report);
        assert!(matches!(
            find_source::<HevcBlockError>(&replay),
            Some(HevcBlockError::ReferencePoc {
                list: 1,
                index: 0,
                ..
            })
        ));
        cur.ref_lists.truncate(1);
        rejected(&cur, id, "hevc.missing_ref_lists");
    }

    #[test]
    fn only_deterministic_reconstruction_failures_are_permanent() {
        for issue in [
            VideoIssue::Cancelled,
            Error::Again.into(),
            Error::Eof.into(),
        ] {
            assert!(!permanent_failure(&issue));
        }
        for issue in [
            VideoIssue::MissingCtu(3),
            Error::invalid("inconsistent picture").into(),
            Error::unsupported("unsupported picture").into(),
            Error::Unimplemented("unimplemented picture").into(),
        ] {
            assert!(permanent_failure(&issue));
        }
    }
}
