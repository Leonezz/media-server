//! A trace owns one prediction decision and the corresponding reconstruction
//! blocks and filter neighborhoods. Only the selected slice enters the
//! instrumented entropy readers.

use analyzer_core::{
    AnalysisSession, FrameId, model::BlockRect, model::MotionVector, model::Prediction,
};
use analyzer_playback::{
    model::VideoBlock,
    prediction::{
        Decision, MotionMethod, PredictionTrace, PredictionUnit, PredictorRule, Weighting,
    },
};

use crate::{
    DecodeState, DecodedVideoFrame, PredictionError, dependencies::InputCapture,
    filters::FilterCapture, reconstruction::ReconstructionCapture, video::DecodePurpose,
};

pub(crate) struct Capture {
    pub point: (u32, u32),
    pub display: (u32, u32),
    pub rows: analyzer_core::model::SampleRows,
    pub slice: usize,
    /// Physical bits in the owning coded unit, when the decoder can attribute them.
    pub origin: Option<std::ops::Range<u64>>,
    pub unit: Option<PredictionUnit>,
    pub reconstruction: ReconstructionCapture,
    pub filters: FilterCapture,
    pub inputs: InputCapture,
    duplicate: bool,
}

pub(crate) fn rect(x: usize, y: usize, width: usize, height: usize) -> BlockRect {
    BlockRect {
        x: x as u32,
        y: y as u32,
        width: width as u32,
        height: height as u32,
    }
}

impl Capture {
    pub fn pre_filter<T: Copy + Into<u16>>(&mut self, c: usize, plane: &[T], stride: usize) {
        self.reconstruction.pre_filter(c, plane, stride);
        self.filters.pre_filter(c, plane, stride);
    }

    pub fn contains(&self, area: BlockRect) -> bool {
        self.point.0.wrapping_sub(area.x) < area.width
            && self.point.1.wrapping_sub(area.y) < area.height
    }

    pub fn record(&mut self, unit: PredictionUnit) {
        if self.contains(unit.rect) && self.unit.replace(unit).is_some() {
            self.duplicate = true;
        }
    }

    pub fn intra(
        &mut self,
        area: BlockRect,
        index: usize,
        partition: &'static str,
        decision: Decision,
    ) {
        self.record(PredictionUnit {
            rect: area,
            partition,
            index,
            sub_index: None,
            decision,
            motion: [None; 2],
            weighting: Default::default(),
            collocated: Vec::new(),
        });
    }
}

fn matches_cell(unit: &PredictionUnit, block: VideoBlock) -> bool {
    if block.motion != unit.motion {
        return false;
    }
    // Some backend maps omit intra direction or cannot distinguish PCM
    // from intra. Check only values retained by the ordinary decode.
    match &unit.decision {
        Decision::Intra { mode, .. } => {
            let indexed = block.evidence.intra_mode;
            block.mode == Prediction::Intra && indexed.is_none_or(|m| m == *mode)
        }
        Decision::Palette { .. } => block.mode == Prediction::Palette,
        Decision::Pcm => matches!(block.mode, Prediction::Pcm | Prediction::Intra),
        Decision::NeighborPrediction {
            kind: MotionMethod::Inter,
            ..
        }
        | Decision::Amvp { .. } => block.mode == Prediction::Inter,
        Decision::NeighborPrediction {
            kind: MotionMethod::Skip { .. },
            ..
        } => block.mode == Prediction::Skip,
        Decision::NeighborPrediction { .. } => {
            matches!(block.mode, Prediction::Direct | Prediction::Skip)
        }
        Decision::Merge { .. } => matches!(block.mode, Prediction::Inter | Prediction::Skip),
    }
}

// Verify the whole outlined partition, including the partial cells at a
// conformance window. A wrong split can still match the one clicked vector.
fn matches_partition(
    map: &analyzer_playback::BlockMap,
    unit: &PredictionUnit,
    block: VideoBlock,
) -> bool {
    let area = unit.rect;
    let valid = |start: u32, length: u32| {
        start.is_multiple_of(4)
            && length.is_multiple_of(4)
            && length > 0
            && start % block.unit_size + length <= block.unit_size
    };
    if !valid(area.x, area.width) || !valid(area.y, area.height) {
        return false;
    }
    let rows = block.evidence.rows;
    let crop = rows.grid_window(map.picture_geometry().crop);
    let cells = |start: u32, length: u32, offset: u32, extent: u32| {
        (start.max(offset) / 4..(start + length).min(offset + extent).div_ceil(4))
            .map(move |i| (4 * i).saturating_sub(offset))
    };
    cells(area.y, area.height, crop.y, crop.height).all(|y| {
        cells(area.x, area.width, crop.x, crop.width).all(|x| {
            rows.display_row(y)
                .and_then(|display| map.at(x, display))
                .is_some_and(|other| {
                    other.evidence.rows == rows
                        && other.slice_index == block.slice_index
                        && other.unit == block.unit
                        && matches_cell(unit, other)
                })
        })
    })
}

// Check candidate selection and signed quarter-sample arithmetic independently
// of the final motion field written by the reconstruction backend.
fn consistent(unit: &PredictionUnit) -> bool {
    fn add(v: [i16; 2], d: [i32; 2]) -> [i16; 2] {
        std::array::from_fn(|i| v[i].wrapping_add(d[i] as i16))
    }
    let vectors = unit
        .motion
        .map(|m| m.map(|MotionVector { dx, dy, .. }| [dx, dy]));
    let active = unit.motion.map(|m| m.is_some());
    let weights_match = match unit.weighting {
        Weighting::Default => true,
        Weighting::Implicit(_) => active == [true, true],
        Weighting::ExplicitPlane { lists, .. } => {
            lists.map(|w| w.is_some()) == active && active.contains(&true)
        }
        Weighting::Explicit(weights) => {
            weights.map(|w| w.is_some()) == active && active.contains(&true)
        }
    };
    if !weights_match
        || (!active.contains(&true)
            && !matches!(
                unit.decision,
                Decision::Intra { .. } | Decision::Pcm | Decision::Palette { .. }
            ))
    {
        return false;
    }
    // The nominal 8×8 restriction includes the asymmetric partitions
    // of a 16×16 CU. Their actual prediction rectangles are not square.
    let nominal_8 = matches!(
        (unit.rect.width, unit.rect.height),
        (8, 8) | (4 | 12, 16) | (16, 4 | 12)
    );
    match &unit.decision {
        Decision::Intra {
            selected,
            mode,
            most_probable,
        } => vectors == [None; 2] && selected.is_none_or(|i| most_probable.get(i) == Some(mode)),
        Decision::Pcm => vectors == [None; 2],
        Decision::Palette {
            entries,
            reused,
            escape,
            ..
        } => {
            vectors == [None; 2]
                && *entries <= 64
                && reused <= entries
                && (*escape || *entries != 0)
        }
        Decision::Merge {
            candidates,
            selected,
            suppressed_l1,
            integer_mv,
        } => {
            let Some(chosen) = candidates.get(*selected) else {
                return false;
            };
            let mut mv = chosen.motion;
            for (motion, integer) in mv.iter_mut().zip(integer_mv) {
                if let Some(m) = motion
                    && *integer
                {
                    m.dx &= !3;
                    m.dy &= !3;
                }
            }
            if *suppressed_l1 {
                if (!nominal_8 && !matches!((unit.rect.width, unit.rect.height), (4, 8) | (8, 4)))
                    || mv.contains(&None)
                {
                    return false;
                }
                mv[1] = None;
            }
            mv == unit.motion
        }
        Decision::Amvp {
            lists,
            suppressed_l1,
        } => {
            (!*suppressed_l1 || (nominal_8 && active == [true, false] && lists[1].is_some()))
                && (0..2).all(|i| match (lists[i], vectors[i]) {
                    (Some(p), None) if *suppressed_l1 && i == 1 => {
                        p.selected < 2 && (!p.inferred_zero || p.difference == [0, 0])
                    }
                    (None, None) => true,
                    (Some(p), Some(mv)) => p.candidates.get(p.selected).is_some_and(|&(_, v)| {
                        let expected = if p.integer_mv {
                            add(v.map(|c| c & !3), p.difference.map(|d| d.wrapping_mul(4)))
                        } else {
                            add(v, p.difference)
                        };
                        expected == mv
                            && (!p.inferred_zero || (i == 1 && active[0] && p.difference == [0, 0]))
                    }),
                    _ => false,
                })
        }
        Decision::NeighborPrediction { kind, lists } => {
            let slots = unit.motion.map(|m| m.map(|v| v.ref_idx));
            match kind {
                MotionMethod::TemporalDirect => {
                    return active[0] && slots[1] == Some(0) && lists.iter().all(Option::is_none);
                }
                MotionMethod::Skip { .. } if slots != [Some(0), None] => return false,
                MotionMethod::SpatialDirect {
                    zero_fallback: true,
                    col_zero,
                } => {
                    return !col_zero
                        && slots == [Some(0); 2]
                        && vectors == [Some([0; 2]); 2]
                        && lists.iter().all(|list| {
                            list.as_ref().is_some_and(|p| {
                                p.rule == PredictorRule::DirectZero
                                    && p.difference.is_none()
                                    && p.predictor == [0, 0]
                                    && p.neighbors.iter().flatten().all(|n| n.motion.is_none())
                            })
                        });
                }
                _ => {}
            }
            (0..2).all(|i| {
                let Some(mv) = vectors[i] else {
                    return lists[i].is_none();
                };
                let Some(p) = &lists[i] else { return false };
                if p.difference.is_some() != (*kind == MotionMethod::Inter)
                    || p.rule == PredictorRule::DirectZero
                {
                    return false;
                }
                if matches!(kind, MotionMethod::Skip { forced_zero: true }) {
                    return p.rule == PredictorRule::SkipZero
                        && p.neighbors[2].is_none()
                        && p.predictor == [0, 0]
                        && mv == [0, 0];
                }
                if p.rule == PredictorRule::SkipZero {
                    return false;
                }
                if matches!(kind, MotionMethod::SpatialDirect { col_zero: true, .. })
                    && slots[i] == Some(0)
                {
                    return mv == [0; 2];
                }
                add(p.predictor, p.difference.unwrap_or_default().map(i32::from)) == mv
            })
        }
    }
}

impl<T: crate::video::PictureDecoder> crate::video::Decoder<T> {
    /// Replay a locked visible luma sample on an auxiliary cursor. Never
    /// publish partial decisions, even if a late failure leaves pixels intact.
    pub fn trace_prediction(
        &mut self,
        session: &AnalysisSession,
        frame: FrameId,
        expected: &DecodedVideoFrame,
        point: impl Into<analyzer_playback::prediction::TracePoint>,
        cancelled: impl FnMut() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        let result = self.trace_sample(session, frame, expected, point.into(), cancelled);
        if result.is_err() {
            // No partially verified or cancelled cursor may serve the next probe.
            *self = Self::default();
        }
        result
    }

    fn trace_sample(
        &mut self,
        session: &AnalysisSession,
        frame: FrameId,
        expected: &DecodedVideoFrame,
        point: analyzer_playback::prediction::TracePoint,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        let indexed = session.frame(frame).ok_or("Missing selected picture")?;
        if indexed.is_corrupted || indexed.is_error_propagated {
            return Err("Prediction trace unavailable for damaged pictures".into());
        }
        if let Some(error) = &expected.block_error {
            return Err(error.clone().into());
        }
        let visible = point.visible;
        let map = expected
            .blocks
            .as_ref()
            .map(|m| m.for_component(point.component))
            .filter(|m| m.motion_grid().is_some())
            .ok_or("No verified block map")?;
        let block = map
            .at(visible.0, visible.1)
            .ok_or("Sample outside the visible picture")?;
        if block
            .evidence
            .colour_plane
            .is_some_and(|c| c != point.component)
        {
            return Err("Prediction grid belongs to another component".into());
        }
        let picture = session
            .picture_references(frame)
            .ok_or("Missing reference index")?;
        let slice = picture
            .slices
            .get(block.slice_index)
            .ok_or("Missing prediction slice")?;
        if slice.colour_plane_id != block.evidence.colour_plane.map(|c| c as u8) {
            return Err("Prediction component disagrees with the indexed slice".into());
        }
        let crop = map.picture_geometry().crop;
        let rows = block.evidence.rows;
        let display = (visible.0 + crop.x, visible.1 + crop.y);
        let coded = (display.0, rows.grid_row(display.1));
        if rows.display_row(coded.1) != Some(display.1) {
            return Err("Selected line disagrees with the decoded grid".into());
        }
        let mut capture = Capture {
            display,
            rows,
            point: coded,
            slice: block.slice_index,
            origin: None,
            unit: None,
            reconstruction: ReconstructionCapture::new(
                coded,
                expected.source_bit_depth(),
                expected.layout(),
            ),
            filters: FilterCapture::new(coded, rows.grid_window(crop), expected.layout()),
            inputs: InputCapture::new(
                coded,
                map.picture_geometry(),
                &slice.lists,
                expected.source_bit_depth(),
                expected.layout(),
            ),
            duplicate: false,
        };
        let repeated =
            self.0
                .repeat_probe(session, indexed, expected, &mut capture, &mut cancelled)?;
        if !repeated {
            let replay = self.decode(
                session,
                frame,
                DecodePurpose::Analysis,
                Some(&mut capture),
                &mut cancelled,
                &mut None,
            );
            let replay = match replay {
                DecodeState::Ready(f) => f,
                DecodeState::CorruptedBestEffort { reason, .. } => {
                    return Err(PredictionError::Replay(reason));
                }
                DecodeState::Undecodable { missing_prereq, .. } => {
                    return Err(PredictionError::Replay(missing_prereq));
                }
            };
            if let Some(error) = replay.block_error {
                return Err(error.into());
            }
            if replay != *expected {
                return Err(
                    "Prediction replay disagrees with the displayed picture or block map".into(),
                );
            }
        }
        if cancelled() {
            return Err("Prediction replay cancelled".into());
        }
        let unit = capture
            .unit
            .ok_or("Decoder did not expose this prediction unit")?;
        if capture.duplicate || !consistent(&unit) || !matches_partition(map, &unit, block) {
            return Err("Prediction decisions disagree with the decoded motion field".into());
        }
        for input in &unit.collocated {
            if slice
                .lists
                .get(input.list)
                .and_then(|slots| slots.get(input.index))
                .is_none_or(Option::is_none)
            {
                return Err("Missing collocated reference slot".into());
            }
        }
        for (list, mv) in unit.motion.iter().enumerate() {
            if let Some(mv) = mv
                && !matches!(slice.lists[list].get(mv.slot()), Some(Some(_)))
            {
                return Err("Missing selected reference slot".into());
            }
        }
        let reconstruction = capture.reconstruction.finish();
        let filters = capture.filters.finish(map, expected, &reconstruction, rows);
        let inputs = capture
            .inputs
            .finish(&unit, &reconstruction, filters.as_deref().ok());
        let origin = capture
            .origin
            .map(|bits| analyzer_playback::prediction::UnitOrigin {
                source_id: session.source_id,
                revision: session.revision,
                unit: slice.sub_unit_id,
                bits,
            });
        if let Some(link) = &origin
            && link
                .resolve(session)
                .is_none_or(|s| session.presentation().reconstruction_record(s) != frame)
        {
            return Err("Block origin is outside the selected coded unit".into());
        }
        Ok(PredictionTrace {
            origin,
            source_id: session.source_id,
            revision: session.revision,
            frame,
            slice: slice.sub_unit_id,
            visible,
            coded,
            block,
            unit,
            reconstruction,
            filters,
            inputs,
        })
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::ByteSource;

    use super::*;
    use crate::VideoDecoder;

    #[test]
    fn inferred_avc_vectors_require_the_matching_slots_rules_and_weights() {
        use analyzer_playback::prediction::{NeighborPredictor, Weight};
        let zero = Some(MotionVector {
            field: None,
            dx: 0,
            dy: 0,
            ref_idx: 0,
        });
        let predictor = |rule| {
            Some(NeighborPredictor {
                neighbors: [None; 3],
                rule,
                predictor: [0; 2],
                difference: None,
            })
        };
        let mut unit = PredictionUnit {
            rect: rect(0, 0, 16, 16),
            partition: "P Skip",
            index: 0,
            sub_index: None,
            decision: Decision::NeighborPrediction {
                kind: MotionMethod::Skip { forced_zero: true },
                lists: [predictor(PredictorRule::SkipZero), None],
            },
            motion: [zero, None],
            weighting: Weighting::Default,
            collocated: Vec::new(),
        };
        assert!(consistent(&unit));
        unit.motion[0].as_mut().unwrap().ref_idx = 1;
        assert!(!consistent(&unit));
        unit.motion = [zero, None];
        unit.weighting = Weighting::Implicit([32, 32]);
        assert!(!consistent(&unit));
        let weights = Some(
            [Weight {
                weight: 1,
                offset: 0,
                log2_denom: 0,
            }; 3],
        );
        unit.weighting = Weighting::Explicit([weights, None]);
        assert!(consistent(&unit));
        unit.weighting = Weighting::Explicit([weights, weights]);
        assert!(!consistent(&unit));
        unit.motion = [zero; 2];
        unit.decision = Decision::NeighborPrediction {
            kind: MotionMethod::SpatialDirect {
                zero_fallback: true,
                col_zero: false,
            },
            lists: std::array::from_fn(|_| predictor(PredictorRule::DirectZero)),
        };
        assert!(consistent(&unit));
        unit.motion[1].as_mut().unwrap().ref_idx = 1;
        assert!(!consistent(&unit));
        unit.motion = [zero; 2];
        unit.decision = Decision::NeighborPrediction {
            kind: MotionMethod::SpatialDirect {
                zero_fallback: false,
                col_zero: true,
            },
            lists: [predictor(PredictorRule::Median), None],
        };
        assert!(!consistent(&unit));
        unit.motion[1] = None;
        unit.weighting = Weighting::Default;
        assert!(consistent(&unit));
        unit.motion[0].as_mut().unwrap().dx = 1;
        assert!(!consistent(&unit));
    }

    #[test]
    fn repeated_probes_replay_one_picture_and_recheck_the_preview() {
        for (bytes, format, id) in [
            (
                include_bytes!("../tests/avc_cabac.h264").as_slice(),
                analyzer_inputs::formats::AVC_ANNEX_B,
                FrameId(4),
            ),
            (
                include_bytes!("../tests/translation.h265").as_slice(),
                analyzer_inputs::formats::HEVC_ANNEX_B,
                FrameId(5),
            ),
        ] {
            let session = analyzer_inputs::Inputs::from_source(
                ByteSource::from_bytes("trace", bytes.into()),
                format,
            )
            .unwrap();
            let state = crate::playback().video().decode_frame(&session, id);
            let picture = state.frame().unwrap();
            let mut cursor = crate::playback().video();
            cursor
                .trace_prediction(&session, id, picture, (0, 0), || false)
                .unwrap();
            let probe = |decoder: &mut analyzer_playback::VideoCursor| {
                let mut polls = 0;
                let result = decoder
                    .trace_prediction(&session, id, picture, (32, 32), || {
                        polls += 1;
                        false
                    })
                    .unwrap();
                (result, polls)
            };
            let (warm, visits) = probe(&mut cursor);
            let (cold, full) = probe(&mut crate::playback().video());
            assert_eq!(warm, cold);
            assert!(visits < full, "{visits} vs {full}");
            let mut wrong = picture.clone();
            crate::test_planes::flip_low_bit(
                &mut wrong,
                analyzer_playback::reconstruction::Component::Y,
            );
            assert!(
                cursor
                    .trace_prediction(&session, id, &wrong, (32, 32), || false)
                    .is_err()
            );
            assert_eq!(probe(&mut cursor), (cold.clone(), full));
            assert!(
                cursor
                    .trace_prediction(&session, id, picture, (0, 0), || true)
                    .is_err()
            );
            assert_eq!(probe(&mut cursor), (cold, full));
        }
    }

    #[test]
    fn tracing_a_reference_never_skips_its_commit_during_a_later_seek() {
        for (bytes, format, id) in [
            (
                include_bytes!("../tests/avc_cabac.h264").as_slice(),
                analyzer_inputs::formats::AVC_ANNEX_B,
                FrameId(3),
            ),
            (
                include_bytes!("../tests/translation.h265").as_slice(),
                analyzer_inputs::formats::HEVC_ANNEX_B,
                FrameId(4),
            ),
        ] {
            let session = analyzer_inputs::Inputs::from_source(
                ByteSource::from_bytes("trace", bytes.into()),
                format,
            )
            .unwrap();
            let state = crate::playback().video().decode_frame(&session, id);
            let mut cursor = crate::playback().video();
            cursor
                .trace_prediction(&session, id, state.frame().unwrap(), (32, 32), || false)
                .unwrap();
            let next = FrameId(id.0 + 1);
            let cold = crate::playback().video().decode_frame(&session, next);
            assert_eq!(
                cursor.decode_frame(&session, next).frame().unwrap(),
                cold.frame().unwrap()
            );
        }
    }

    #[test]
    fn a_correct_vector_at_the_probe_cannot_validate_an_oversized_partition() {
        let bytes = include_bytes!("../tests/split.h265");
        let source = ByteSource::from_bytes("split.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let id = FrameId(4);
        let state = crate::playback().video().decode_frame(&session, id);
        let frame = state.frame().unwrap();
        let mut trace = crate::playback()
            .video()
            .trace_prediction(&session, id, frame, (10, 12), || false)
            .unwrap();
        let map = frame.blocks.as_ref().unwrap();
        // The lower 16×4 uses a different vector from the upper 16×12.
        trace.unit.rect = trace.block.unit;
        assert!(matches_cell(&trace.unit, trace.block));
        assert!(!matches_partition(map, &trace.unit, trace.block));
    }
}
