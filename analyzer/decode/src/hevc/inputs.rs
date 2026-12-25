//! Bind borrowed codec observations to one selected sample. No prediction,
//! interpolation or filtering is repeated by the adapter.

use analyzer_core::FrameId;
use analyzer_playback::{
    dependencies::{InputKind, ReadRole, SampleRead},
    prediction::{
        Amvp, CandidateOrigin, Collocated, Decision, MergeCandidate, PredictionUnit, TemporalScale,
        Weight, Weighting,
    },
    reconstruction::{
        FilterSettings, PaletteSample, ResidualSource, SaoMerge, Scan, Transform, TransformKind,
    },
};
use codec_hevc::decode::{DecodedPicture, Image, SaoMerge as Merge, Segment, trace as h};

use crate::{errors::VideoIssue, prediction::Capture};

use super::blocks::{area, geometry, vector};

pub(super) struct Probe<'a> {
    capture: &'a mut Capture,
    poc_shift: i64,
    issue: Option<VideoIssue>,
}

impl<'a> Probe<'a> {
    pub fn new(capture: &'a mut Capture, poc_shift: i64) -> Self {
        Self {
            capture,
            poc_shift,
            issue: None,
        }
    }

    pub fn watch(&mut self) -> h::Watch<'_> {
        let (x, y) = self.capture.point;
        h::Watch {
            point: (x as usize, y as usize),
            observer: self,
        }
    }

    pub fn finish(
        self,
        picture: &DecodedPicture,
        segments: &[Segment<'_>],
    ) -> Result<(), VideoIssue> {
        if let Some(issue) = self.issue {
            return Err(issue);
        }
        let capture = self.capture;
        let origin = picture.origin.ok_or("Missing HEVC coding unit origin")?;
        let segment = segments.get(origin.segment).ok_or("Unknown HEVC segment")?;
        let data = picture.blocks.as_ref().ok_or("Missing HEVC block map")?;
        let (x, y) = (capture.point.0 as usize, capture.point.1 as usize);
        let (ctu, _) = data
            .at(x, y)
            .ok_or("Selected HEVC sample outside picture")?;
        let start = origin.cu.start.to_wire_bits();
        let end = origin.cu.end.to_wire_bits();
        if origin.segment != capture.slice
            || ctu.segment != capture.slice
            || origin.ctu_address != data.address(x, y)
            || start > end
            || start < u64::from(origin.substream_offset) * 8
            || end > segment.nal.len() as u64 * 8
        {
            return Err("HEVC coding unit disagrees with the selected segment".into());
        }
        // A complete CU may be decided entirely from the existing CABAC
        // registers. Its slice still owns the result, but a bit jump would
        // point at another CU's refill or the following termination flag.
        capture.origin = (start < end).then_some(start..end);
        capture.filters.sao_merge = ctu.merge.map(|source| match source {
            Merge::Left(i) => SaoMerge::Left(i as u32),
            Merge::Above(i) => SaoMerge::Above(i as u32),
        });
        capture.filters.settings = Some(FilterSettings::Adaptive {
            picture_deblock: data.ctus.iter().any(|ctu| ctu.deblock.is_some()),
            picture_sao: data.ctus.iter().any(|ctu| ctu.sao_enabled.contains(&true)),
            merge: capture.filters.sao_merge,
        });
        Ok(())
    }
}

fn origin(source: h::CandidateSource) -> CandidateOrigin {
    match source {
        h::CandidateSource::Neighbor(name) => CandidateOrigin::Spatial(name),
        h::CandidateSource::Temporal => CandidateOrigin::Temporal,
        h::CandidateSource::Pair(l0, l1) => CandidateOrigin::Combined { l0, l1 },
        h::CandidateSource::Zero => CandidateOrigin::Zero,
    }
}

fn coordinates((x, y): (usize, usize)) -> (u32, u32) {
    (x as u32, y as u32)
}

fn sample(s: h::Sample, role: ReadRole) -> SampleRead {
    SampleRead::new(coordinates(s.at), s.value, role)
}

impl h::Observer for Probe<'_> {
    fn prediction(&mut self, unit: h::Prediction) {
        let decision = match unit.decision {
            h::Decision::Pcm => Decision::Pcm,
            h::Decision::Palette {
                entries,
                reused,
                escape,
                transpose,
            } => Decision::Palette {
                entries,
                reused,
                escape,
                transpose,
            },
            h::Decision::Intra {
                mode,
                most_probable,
                selected,
            } => Decision::Intra {
                mode,
                most_probable: most_probable.to_vec(),
                selected,
            },
            h::Decision::Merge {
                selected,
                candidates,
                suppressed_l1,
                integer_mv,
            } => Decision::Merge {
                selected,
                suppressed_l1,
                integer_mv,
                candidates: candidates
                    .into_iter()
                    .map(|candidate| MergeCandidate {
                        origin: origin(candidate.source),
                        motion: candidate.motion.map(|m| m.map(vector)),
                    })
                    .collect(),
            },
            h::Decision::Amvp {
                lists,
                suppressed_l1,
            } => Decision::Amvp {
                suppressed_l1,
                lists: lists.map(|item| {
                    item.map(|p| Amvp {
                        candidates: p.candidates.map(|(src, v)| (origin(src), v)),
                        selected: p.selected,
                        difference: p.mvd,
                        integer_mv: p.integer_mv,
                        inferred_zero: p.inferred_zero,
                    })
                }),
            },
        };
        if matches!(
            decision,
            Decision::Pcm | Decision::Palette { .. } | Decision::Intra { .. }
        ) {
            self.capture
                .intra(area(unit.rect), unit.index, unit.partition, decision);
            return;
        }
        let weighting = unit.weights.map_or(Weighting::Default, |lists| {
            Weighting::Explicit(lists.map(|item| {
                item.map(|planes| {
                    planes.map(|w| Weight {
                        weight: i32::from(w.weight),
                        offset: w.offset,
                        log2_denom: w.log2_denom,
                    })
                })
            }))
        });
        let mut collocated = Vec::with_capacity(unit.temporal.len());
        for t in unit.temporal {
            let Some(poc) = t
                .reference_poc
                .checked_add(self.poc_shift)
                .and_then(|v| i32::try_from(v).ok())
            else {
                self.issue = Some(VideoIssue::Invalid(
                    "HEVC collocated POC exceeds trace precision",
                ));
                return;
            };
            collocated.push(Collocated {
                list: t.list,
                index: t.index,
                position: coordinates(t.position),
                motion: Some((t.vector.0, vector(t.vector.1))),
                reference_poc: Some(poc),
                scaling: t
                    .scale
                    .map(|[td, tb, factor]| TemporalScale { td, tb, factor }),
                predictor: Some((t.destination, t.predictor)),
            });
        }
        self.capture.record(PredictionUnit {
            rect: area(unit.rect),
            partition: unit.partition,
            index: unit.index,
            sub_index: None,
            decision,
            motion: unit.motion.map(|m| m.map(vector)),
            weighting,
            collocated,
        });
    }

    fn residual(&mut self, block: h::Residual<'_>) {
        let out = &mut self.capture.reconstruction;
        match block {
            h::Residual::Skip(r) => out.coding_unit(r.x, r.y, r.width, ResidualSource::Skip),
            h::Residual::Pcm(r) => out.coding_unit(r.x, r.y, r.width, ResidualSource::Pcm),
            h::Residual::Palette { c, rect, samples } => {
                let samples = samples
                    .into_iter()
                    .map(|s| match s {
                        h::PaletteSample::Entry { index, predictor } => {
                            PaletteSample::Entry { index, predictor }
                        }
                        h::PaletteSample::Escape { value, qp } => {
                            PaletteSample::Escape { value, qp }
                        }
                    })
                    .collect();
                out.direct(c, area(rect), ResidualSource::Palette(samples), None);
            }
            h::Residual::NoTree(r) => {
                out.coding_unit(r.x, r.y, r.width, ResidualSource::NoTransformTree)
            }
            h::Residual::Uncoded { c, rect: r } => out.uncoded(c, r.x, r.y, r.width, None),
            h::Residual::Applied {
                c,
                rect,
                input,
                predictor,
                residual,
            } => {
                let transform = |t: h::Transform| {
                    Box::new(Transform {
                        kind: match t.kind {
                            h::TransformKind::Dct => TransformKind::Dct,
                            h::TransformKind::Dst => TransformKind::Dst,
                            h::TransformKind::Skip => TransformKind::TransformSkip,
                            h::TransformKind::Bypass => TransformKind::TransquantBypass,
                        },
                        qp: t.qp,
                        scan: match t.scan {
                            h::Scan::Diagonal => Scan::Diagonal,
                            h::Scan::Horizontal => Scan::Horizontal,
                            h::Scan::Vertical => Scan::Vertical,
                        },
                        scan_to_raster: t.scan_to_raster.to_vec(),
                        levels: t.levels,
                        dequantized: t.dequantized,
                        before_modification: t.before_modification,
                    })
                };
                let source = match input {
                    h::ResidualInput::Transform(t) => ResidualSource::Coded(transform(t)),
                    h::ResidualInput::AdaptiveColour {
                        transform: local,
                        scale,
                        before,
                        bypass,
                    } => ResidualSource::AdaptiveColour {
                        transform: local.map(transform),
                        scale,
                        before,
                        bypass,
                    },
                    h::ResidualInput::CrossComponent {
                        scale,
                        transform: local,
                    } => ResidualSource::CrossComponent {
                        scale,
                        transform: local.map(transform),
                    },
                };
                out.applied(c, area(rect), source, predictor.to_vec(), residual.to_vec());
            }
        }
    }

    fn inputs(&mut self, c: usize, reads: h::Inputs<'_>) {
        record_inputs(&mut self.capture.inputs, c, reads);
    }

    fn stage(&mut self, stage: h::Stage, image: &Image) {
        for (c, plane) in image
            .planes
            .iter()
            .take(image.component_count())
            .enumerate()
        {
            let stride = image.stride(c);
            match stage {
                h::Stage::BeforeDeblocking => self.capture.pre_filter(c, plane, stride),
                h::Stage::Deblocked => {
                    let Some((x, y)) = self.capture.inputs.selected(c) else {
                        self.issue.get_or_insert(VideoIssue::Invalid(
                            "Incompatible HEVC sample geometry",
                        ));
                        continue;
                    };
                    let actual = plane[y as usize * stride + x as usize];
                    for vertical in [true, false] {
                        self.capture.inputs.check_edge(c, vertical, actual);
                    }
                    self.capture.filters.deblocked(c, plane, stride);
                }
                h::Stage::AfterSao => self.capture.filters.after_sao(c, plane, stride),
            }
        }
    }
}

fn record_inputs(inputs: &mut crate::dependencies::InputCapture, c: usize, reads: h::Inputs<'_>) {
    match reads {
        h::Inputs::Intra {
            rect,
            mode,
            top,
            left,
            corner,
        } => {
            inputs.intra(
                c,
                area(rect),
                mode,
                top.iter().copied(),
                left.iter().copied(),
                corner,
            );
        }
        h::Inputs::Inter {
            list,
            motion,
            frame,
            before_filter,
            image,
            phase,
            interpolated,
            fractional_bits,
            taps,
        } => {
            let reads = taps
                .iter()
                .map(|tap| {
                    let mut read = sample(tap.sample, ReadRole::Fir(tap.weights));
                    if (read.at.0 as i32, read.at.1 as i32) != tap.requested {
                        read.extended_from = Some(tap.requested);
                    }
                    read
                })
                .collect();
            inputs.record(
                c,
                InputKind::Inter {
                    list,
                    slot: usize::from(motion.index),
                    frame: FrameId(frame),
                    before_filter,
                    geometry: geometry(image.width, image.height, image.crop),
                    motion_qpel: motion.mv,
                    phase,
                    denominator: if c == 0 { 4 } else { 8 },
                    interpolated,
                    fractional_bits,
                },
                reads,
            );
        }
        h::Inputs::Deblock {
            vertical,
            edge,
            order,
            strength,
            before,
            after,
            samples,
        } => {
            inputs.record(
                c,
                InputKind::Deblock {
                    vertical,
                    edge: coordinates(edge),
                    order,
                    strength,
                    before,
                    after,
                },
                samples
                    .iter()
                    .map(|&s| sample(s, ReadRole::Kernel))
                    .collect(),
            );
        }
        h::Inputs::Sao {
            edge_class,
            offset,
            center,
            after,
            neighbors,
        } => {
            let reads = std::iter::once(sample(center, ReadRole::Center))
                .chain(neighbors.iter().map(|&s| sample(s, ReadRole::SaoNeighbor)))
                .collect();
            inputs.record(
                c,
                InputKind::Sao {
                    edge_class,
                    offset,
                    before: center.value,
                    after,
                },
                reads,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependencies::InputCapture;
    use codec_hevc::decode::{Motion, Rect};

    #[test]
    fn filter_and_motion_reads_keep_native_values_and_repeated_edge_taps() {
        let image = Image {
            width: 16,
            height: 16,
            crop: Rect {
                x: 2,
                y: 2,
                width: 12,
                height: 12,
            },
            bit_depth: 12,
            chroma_format: codec_hevc::params::HevcChromaFormatIdc::Chroma420,
            video_signal: None,
            planes: [vec![0; 256], vec![4079; 64], vec![0; 64]],
        };
        let area = geometry(image.width, image.height, image.crop);
        let mut inputs = InputCapture::new(
            (2, 2),
            area,
            &[vec![], vec![Some(FrameId(11))]],
            12,
            analyzer_playback::PlaneLayout::Yuv420,
        );
        let center = h::Sample {
            at: (0, 0),
            value: 4079,
        };
        let taps = [
            h::Tap {
                sample: center,
                requested: (-1, 0),
                weights: [-4, 64],
            },
            h::Tap {
                sample: center,
                requested: (0, 0),
                weights: [36, 64],
            },
        ];
        record_inputs(
            &mut inputs,
            1,
            h::Inputs::Inter {
                list: 1,
                motion: Motion {
                    index: 0,
                    mv: [-4, -8],
                },
                frame: 11,
                before_filter: false,
                image: &image,
                phase: [4, 0],
                interpolated: -71,
                fractional_bits: 2,
                taps: &taps,
            },
        );
        record_inputs(
            &mut inputs,
            1,
            h::Inputs::Deblock {
                vertical: true,
                edge: (4, 1),
                order: 0,
                strength: 2,
                before: 4079,
                after: 4067,
                samples: &[center],
            },
        );
        inputs.check_edge(1, true, 4067);
        record_inputs(
            &mut inputs,
            1,
            h::Inputs::Sao {
                edge_class: Some(1),
                offset: -12,
                center: h::Sample {
                    at: (1, 1),
                    value: 4067,
                },
                after: 4055,
                neighbors: &[center],
            },
        );
        let [inter, deblock, sao] = inputs.plane(1).groups.as_slice() else {
            panic!("missing selected chroma reads")
        };
        assert!(
            matches!(inter.kind,InputKind::Inter{frame:FrameId(11),list:1,slot:0,interpolated:-71,denominator:8,
            phase:[4,0],fractional_bits:2,geometry,..} if geometry == area)
        );
        assert_eq!(inter.reads[0].at, inter.reads[1].at);
        assert_eq!(inter.reads[0].extended_from, Some((-1, 0)));
        assert_eq!(inter.reads[1].extended_from, None);
        assert_eq!(inter.reads[0].role, ReadRole::Fir([-4, 64]));
        assert_eq!(inter.reads[1].value, 4079);
        assert_eq!(deblock.reads[0].role, ReadRole::Kernel);
        assert_eq!(sao.reads[0].role, ReadRole::Center);
        assert_eq!(sao.reads[0].value, 4067);
        assert_eq!(sao.reads[1].role, ReadRole::SaoNeighbor);
        assert!(inputs.plane(1).issue.is_none());
        assert!(inputs.plane(0).groups.is_empty());
    }
}
