use analyzer_core::AnalysisSession;
use analyzer_playback::{
    AlphaSample, DecodedVideoFrame,
    dependencies::{Limits, Link, Observation, Stage},
    prediction::TracePoint,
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
    let pixel = frame
        .probe_pixel(point.0, point.1)
        .ok_or(ProbeError::Usage("point is outside picture"))?;
    report.selection["component"] = json!(plane);
    let Some(component) = plane.color() else {
        let alpha = pixel
            .alpha
            .ok_or(ProbeError::Unavailable("picture has no alpha plane"))?;
        report.data["samples"] = json!({"bit_depth":alpha.bit_depth, "component_xy":point,
            "value":alpha.value, "alpha":alpha_code(alpha)});
        report.data["preview"] = json!({"bit_depth":8,"component_xy":point,
            "value":alpha.to_u8(),"alpha":alpha.to_u8(),"rgb":[pixel.r,pixel.g,pixel.b]});
        if q.operation == Operation::Trace {
            report.selection["depth"] = 0.into();
            let result =
                analyzer_runtime::dependencies::probe_alpha(s, target.record, frame, point, || {
                    false
                })
                .ok_or(ProbeError::Unavailable(
                    "no alpha run evidence for this picture",
                ))?;
            let run = match result {
                Err(analyzer_playback::PredictionError::Evidence(error)) => {
                    report.partial(json!({"code":reason(error)}));
                    return Ok(());
                }
                result => result?,
            };
            report.data["origin"] = json!(run.origin);
            report.data["native"] = json!({
                "kind":"alpha_run", "rows":run.rows, "field_xy":run.field_point, "slice":run.slice,
                "entry":run.entry, "first":run.run.start, "selected":run.selected,
                "index_in_run":run.index_in_run(), "length":run.run.len(),
                "initial":run.previous.is_none(), "previous":run.base_value(), "difference":run.difference,
                "value":run.sample.value, "bit_depth":run.sample.bit_depth,
                "difference_origin":run.difference_origin,"run_origin":run.run_origin
            });
        }
        return Ok(());
    };
    let trace_point = TracePoint {
        visible: point,
        component,
    };
    let component_xy = frame
        .component_point(component, point)
        .ok_or(ProbeError::Unavailable("picture has no such component"))?;
    let color = frame.layout() != analyzer_playback::PlaneLayout::Monochrome;
    let codes = |depth: u8| {
        let shift = frame.source_bit_depth() - depth;
        let values = [pixel.luma_y, pixel.chroma_u, pixel.chroma_v].map(|v| v >> shift);
        json!({"bit_depth":depth,"component_xy":component_xy,"value":values[component as usize],
            "y":values[0],"cb":color.then_some(values[1]),"cr":color.then_some(values[2])})
    };
    report.data["samples"] = codes(frame.source_bit_depth());
    report.data["preview"] = codes(8);
    report.data["preview"]["rgb"] = json!([pixel.r, pixel.g, pixel.b]);
    if let Some(alpha) = pixel.alpha {
        report.data["samples"]["alpha"] = alpha_code(alpha);
        report.data["preview"]["alpha"] = alpha.to_u8().into();
    }
    let depth = q.depth.unwrap_or_default();
    if q.operation == Operation::Trace {
        report.selection["depth"] = depth.into();
    }
    let Some(blocks) = frame.blocks.as_ref() else {
        if q.operation == Operation::Trace {
            return Err(ProbeError::Unavailable("no captured prediction evidence"));
        }
        report.partial(
            json!({"code":"not_captured","stage":frame.block_error.as_ref().map(|e|e.stage())}),
        );
        return Ok(());
    };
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
    if let Some(c) = trace.block.evidence.colour_plane {
        report.data["colour_plane_id"] = (c as u8).into();
        report.data["unit_id"] = json!(trace.slice);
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

fn alpha_code(alpha: AlphaSample) -> Value {
    json!({"bit_depth":alpha.bit_depth,"value":alpha.value})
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
