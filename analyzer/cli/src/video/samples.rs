use analyzer_core::AnalysisSession;
use analyzer_playback::{
    DecodedVideoFrame,
    dependencies::{Limits, Link, Observation, Stage},
    prediction::TracePoint,
    reconstruction::Component,
    regions::{EvidenceError, SampleEvidence},
};
use serde_json::{Value, json};

use super::{Operation, Request, Target, decode::vector};
use crate::{ProbeError, output::Report};

pub(super) fn probe(
    s: &AnalysisSession,
    target: Target,
    frame: &DecodedVideoFrame,
    q: &Request,
    report: &mut Report,
) -> Result<(), ProbeError> {
    let point = q.xy.ok_or(ProbeError::Usage("expected --xy"))?;
    let plane = q.component.unwrap_or_default();
    let component = Component::from(plane);
    let trace_point = TracePoint {
        visible: point,
        component,
    };
    let pixel = frame
        .probe_pixel(point.0, point.1)
        .ok_or(ProbeError::Usage("point is outside picture"))?;
    let component_xy = frame
        .component_point(component, point)
        .ok_or(ProbeError::Unavailable("picture has no such component"))?;
    report.selection["component"] = json!(plane);
    let color = frame.layout() != analyzer_playback::PlaneLayout::Monochrome;
    let codes = |depth: u8| {
        let shift = frame.source_bit_depth() - depth;
        let values = [pixel.luma_y, pixel.chroma_u, pixel.chroma_v].map(|v| v >> shift);
        json!({"bit_depth":depth,"component_xy":component_xy,"value":values[component as usize],
            "y":values[0],"cb":color.then_some(values[1]),"cr":color.then_some(values[2])})
    };
    report.data["samples"] = codes(frame.source_bit_depth());
    report.data["preview"] = codes(8);
    report.data["preview"]["rgb"] = json!(pixel.rgb);
    if let Some(alpha) = pixel.alpha {
        report.data["samples"]["alpha"] = json!({"bit_depth":alpha.bit_depth,"value":alpha.value});
        report.data["preview"]["alpha"] = alpha.to_u8().into();
    }
    let depth = q.depth.unwrap_or_default();
    if q.operation == Operation::Trace {
        report.selection["depth"] = depth.into();
        use analyzer_playback::VideoProbes;
        if let Some(model @ (VideoProbes::Av2Blocks | VideoProbes::CodingUnits)) =
            analyzer_decode::playback().video_probes(s, target.record)
        {
            use analyzer_playback::dependencies::{DependencyError, native};
            let picture = target
                .picture
                .ok_or(ProbeError::Unavailable("missing picture producer"))?;
            let request = native::Request {
                picture,
                component,
                positions: native::Positions::Lock {
                    visible: point,
                    display: target.display,
                },
            };
            let graph = analyzer_runtime::dependencies::trace_native(
                s, request, frame, Limits { depth, ..Limits::default() },
                analyzer_decode::native_samples, || false,
            ).map_err(|error| match error {
                DependencyError::Region { reason: Link::Unverified, .. } =>
                    ProbeError::Unavailable(if model == VideoProbes::Av2Blocks {
                        "AV2 trace requires a whole-picture inactive BRU copy, single-reference local or global affine prediction, an equal blend of two local warps, two global warps or a global warp and a translation, a wedge blend of two local warps, or verified translation with one or two references. Affine prediction reports the 8x8 or extended 4x4 kernel selected for this component. Single prediction, plain average, signed CWP (explicit or inherited from a skip candidate), wedge and difference masks allow resampling on any input. A chroma difference mask requires the full luma footprint and both luma predictions at each position. An implicit border mask requires two unscaled references. Excludes refinement, residuals and loop filters (8- or 10-bit Y and 4:2:0, 4:2:2 or 4:4:4 Cb/Cr). Chroma translation needs one owning luma block. Fractional and scaled translation use regular, smooth, sharp or bilinear filters. Translation supports luma leaves up to 256x256, including difference masks. Wedge masks require luma leaves up to 64x64. All modes require visible source samples and an output without display grain"
                    } else {
                        "VVC trace requires verified unfiltered, unscaled translation (Skip or AMVP without coded residuals) for Y or 4:2:0, 4:2:2 or 4:4:4 Cb/Cr. When deblocking is enabled, select a point beyond its possible writes at coding and transform block edges. Two lists require default averaging without DMVR or BDOF. Explicit weights require one list and 8, 10 or 12 bits"
                    }),
                DependencyError::Region { reason: Link::OutsideCrop, .. } =>
                    ProbeError::Unavailable("a required sample lies outside its decoded crop"),
                DependencyError::Region { reason: Link::InputMismatch, .. } =>
                    ProbeError::Unavailable("the replayed sample or its source disagrees with the requested reconstruction"),
                error => error.into(),
            })?;
            if graph
                .nodes
                .iter()
                .flat_map(|node| &node.operations)
                .flat_map(|input| &input.edges)
                .any(|edge| edge.link.incomplete() && edge.link != Link::DepthLimit)
            {
                report.partial(json!({"code":"incomplete_dependencies"}));
            }
            report.data["graph"] = serde_json::from_slice(&graph.json()?)?;
            return Ok(());
        }
    }
    let Some(blocks) = frame.blocks.as_ref() else {
        if q.operation == Operation::Trace {
            return Err(ProbeError::Unavailable("no captured prediction evidence"));
        }
        use analyzer_playback::VideoProbes;
        if matches!(
            analyzer_decode::playback().video_probes(s, target.record),
            Some(VideoProbes::PreviewOnly | VideoProbes::CodingUnits | VideoProbes::Av2Blocks)
        ) {
            return Ok(());
        }
        report.partial(
            json!({"code":"not_captured","stage":frame.block_error.as_ref().map(|e|e.stage())}),
        );
        return Ok(());
    };
    if let Some(units) = blocks.coding_units() {
        if let Some(cu) = units.at(point.0, point.1) {
            report.data["coding_unit"] =
                super::decode::coding_unit(cu, units.subblock_at(point.0, point.1));
        }
        return Ok(());
    }
    if let Some(leaves) = blocks.av2_blocks() {
        if let Some(block) = leaves.at(point.0, point.1) {
            report.data["av2_block"] = super::av2::block(block);
        }
        return Ok(());
    }
    if let Some(region) = blocks.regions() {
        report.data["origin"] = json!(region.origin(trace_point));
        let limits = (q.operation == Operation::Trace).then_some(Limits {
            depth,
            ..Limits::default()
        });
        let result = analyzer_runtime::dependencies::probe_region(
            s,
            target.record,
            frame,
            trace_point,
            limits,
            || false,
        );
        let trace = match result {
            Err(analyzer_playback::PredictionError::Evidence(error)) => {
                report.partial(json!({"code":reason(error)}));
                return Ok(());
            }
            result => result?,
        };
        if let Some(error) = trace.sample.input_error {
            report.partial(json!({"code":reason(error)}));
        }
        report.data["native"] = native_sample(&trace.sample, frame.source_bit_depth());
        if let Some(graph) = trace.graph {
            let graph = graph?;
            if graph.nodes.iter().any(|n| {
                n.issue.is_some()
                    || n.operations
                        .iter()
                        .flat_map(|op| &op.edges)
                        .any(|edge| edge.link.incomplete() && edge.link != Link::DepthLimit)
            }) {
                report.partial(json!({"code":"incomplete_dependencies"}));
            }
            report.data["graph"] = serde_json::from_slice(&graph.json()?)?;
        } else if depth > 0 {
            report.partial(
                json!({"code":"not_implemented","operation":"recursive_trace","available_depth":0}),
            );
        }
        return Ok(());
    }
    let playback = analyzer_decode::playback();
    let trace = playback
        .video()
        .trace_prediction(s, target.record, frame, trace_point, || false)?;
    // A slice identifies the coded unit even when all components share it.
    report.data["unit_id"] = json!(trace.slice);
    if let Some(c) = trace.block.evidence.colour_plane {
        report.data["colour_plane_id"] = (c as u8).into();
    }
    if q.operation == Operation::Trace {
        let graph = analyzer_runtime::dependencies::trace_dependencies(
            playback,
            s,
            &trace,
            component,
            Limits {
                depth,
                ..Limits::default()
            },
            || false,
        )?;
        let incomplete = graph.nodes.iter().any(|n| {
            n.issue.is_some()
                || n.operations
                    .iter()
                    .flat_map(|op| &op.edges)
                    .any(|e| e.link.incomplete() && e.link != Link::DepthLimit)
        });
        if incomplete {
            report.partial(json!({"code":"incomplete_dependencies"}));
        }
        report.data["graph"] = serde_json::from_slice(&graph.json()?)?;
    } else {
        let sample = Observation::from_trace(s, &trace, component, Stage::Output, 0)?;
        if sample.issue.is_some() {
            report.partial(json!({"code":"incomplete_prediction"}));
        }
        report.data["native"] = json!(sample);
    }
    Ok(())
}

fn reason(error: EvidenceError) -> &'static str {
    match error {
        EvidenceError::OutsidePicture => "outside_picture",
        EvidenceError::NotCaptured => "not_captured",
        EvidenceError::Budget => "budget_exceeded",
        EvidenceError::MissingReference => "missing_prerequisite",
        EvidenceError::Unverified => "unverified",
    }
}

fn native_sample(sample: &SampleEvidence, depth: u8) -> Value {
    let index = sample.selected;
    let block = &sample.block;
    let stages: Vec<_> = sample
        .stages
        .iter()
        .enumerate()
        .map(|(i, stage)| {
            let (rect, at) = sample.stage_grid(i);
            json!({"name":stage.name,"rect":rect,"selected":at,"value":stage.values.get(at)})
        })
        .collect();
    let inputs: Vec<_> = sample
        .inputs
        .iter()
        .map(|v| {
            json!({
                "component":v.component,"picture":v.picture.map(|p|p.0),"prediction":v.prediction,
                "motion":v.motion.map(vector),"reads":v.reads,"defaults":v.defaults,"note":v.note,
            })
        })
        .collect();
    json!({"bit_depth":depth, "rows":sample.rows, "rect":block.rect,"selected":index,"fields":sample.fields,
        "predictor":block.predictor.get(index),"residual":block.residual.get(index),
        "pre_filter":block.pre_filter.get(index),"stages":stages,"inputs":inputs,
        "resampling":sample.resampling.as_ref().map(|v|json!({"first_stage":v.first_stage,
            "rect":v.rect,"selected":v.selected,"reads":v.reads}))})
}
