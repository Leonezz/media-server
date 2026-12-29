use std::ops::Range;

use analyzer_core::AnalysisSession;
use analyzer_playback::reconstruction::Component;
use serde_json::{Value, json};

use super::{Pair, Sources};
use crate::{
    ProbeError, audio,
    output::Report,
    video::{Target, decode},
};

fn offsets(values: impl Iterator<Item = f64>) -> Result<Value, ProbeError> {
    let mut count = 0usize;
    let mut changed = 0usize;
    let mut first = None;
    let mut peak = 0f64;
    let mut power = 0f64;
    let mut absolute = 0f64;
    for value in values {
        if !value.is_finite() {
            return Err(ProbeError::Unavailable("non-finite decoded value"));
        }
        if value != 0. {
            first.get_or_insert(count);
            changed += 1;
        }
        peak = peak.max(value.abs());
        absolute += value.abs();
        power += value * value;
        count += 1;
    }
    if count == 0 {
        return Err(ProbeError::Unavailable("no paired samples"));
    }
    Ok(
        json!({"samples":count,"changed":changed,"first_changed":first,"max_abs":peak,
        "mean_abs":absolute/count as f64,"rms":(power/count as f64).sqrt()}),
    )
}

fn alpha_row(
    a: &analyzer_playback::DecodedVideoFrame,
    b: &analyzer_playback::DecodedVideoFrame,
) -> Result<Option<Value>, ProbeError> {
    let left = a.planes.alpha();
    let right = b.planes.alpha();
    let mut row = json!({
        "plane":"A", "width":a.width(), "height":a.height(),
        "left_bit_depth":left.map(|p| p.0), "right_bit_depth":right.map(|p| p.0),
        "difference":null, "native_difference":null,
    });
    let status = match (left, right) {
        (None, None) => return Ok(None),
        (Some(_), None) => "left_only",
        (None, Some(_)) => "right_only",
        (Some((da, x)), Some((db, y))) => {
            let preview = |value, bit_depth| {
                f64::from(analyzer_playback::AlphaSample { value, bit_depth }.to_u8())
            };
            let pairs = || x.iter().copied().zip(y.iter().copied());
            row["difference"] = offsets(pairs().map(|(x, y)| preview(y, db) - preview(x, da)))?;
            if da == db {
                row["native_difference"] =
                    offsets(pairs().map(|(x, y)| f64::from(y) - f64::from(x)))?;
                "paired"
            } else {
                "bit_depth_mismatch"
            }
        }
    };
    row["status"] = status.into();
    Ok(Some(row))
}

pub(super) fn frames(s: &Sources<'_>, pair: &Pair) -> Result<Report, ProbeError> {
    let (left, right, ids) = s.frame_pair(pair)?;
    let frame = |source: &AnalysisSession, target: Target| {
        let (frame, damage) = decode::decode(source, target)?;
        if let Some(reason) = damage {
            return Err(ProbeError::Frame(reason));
        }
        Ok(frame)
    };
    let a = frame(s.left, left)?;
    let b = frame(s.right, right)?;
    if (a.width(), a.height(), a.layout(), a.matrix())
        != (b.width(), b.height(), b.layout(), b.matrix())
    {
        return Err(ProbeError::Unavailable(
            "video geometry, plane layout or color matrix differs",
        ));
    }
    let mut rows = Vec::new();
    let da = a.source_bit_depth();
    let db = b.source_bit_depth();
    for component in Component::ALL {
        let Some((w, h)) = a.layout().dimensions(component, (a.width(), a.height())) else {
            continue;
        };
        // Preserve the v1 preview statistics. Only like-depth codes have a
        // common unit. Comparing unlike depths would invent a scale factor.
        let pairs = || a.planes.samples(component).zip(b.planes.samples(component));
        let preview =
            offsets(pairs().map(|(x, y)| f64::from(y >> (db - 8)) - f64::from(x >> (da - 8))))?;
        let native = if da != db {
            Value::Null
        } else if da == 8 {
            preview.clone()
        } else {
            offsets(pairs().map(|(x, y)| f64::from(y) - f64::from(x)))?
        };
        rows.push(
            json!({"plane":a.component_name(component),"width":w,"height":h,"difference":preview,"native_difference":native}),
        );
    }
    if let Some(row) = alpha_row(&a, &b)? {
        rows.push(row);
    }
    let mut report = Report::new(
        "compare.frames",
        Some(s.left),
        ids.selection(),
        json!({
        "measurement":"preview_u8","layout":a.layout(),"matrix":a.matrix().map(|m|format!("{m:?}")),
        "left_bit_depth":da,"right_bit_depth":db,"rows":rows,
        "left_color":a.color.effective(),"right_color":b.color.effective(),
        "native_comparison":if da == db { "sample_codes" } else { "bit_depth_mismatch" }}),
    );
    for (side, name, source, target, image) in [
        ("left", "left_frame", s.left, left, &a),
        ("right", "right_frame", s.right, right, &b),
    ] {
        let mut info = target.selection(source);
        info["pts_us"] = json!(target.pts_us(source));
        decode::report_picture_hash(&mut report, &mut info, source, target, image, Some(side));
        report.data[name] = info;
    }
    Ok(report)
}

pub(super) fn audio(
    s: &Sources<'_>,
    range: Range<i64>,
    left_record: Option<u32>,
    right_record: Option<u32>,
) -> Result<Report, ProbeError> {
    let (left, a) =
        audio::decode::interval(s.left, s.filter.left_track, left_record, range.clone())?;
    let (right, b) =
        audio::decode::interval(s.right, s.filter.right_track, right_record, range.clone())?;
    if a.sample_rate != b.sample_rate || a.layout != b.layout || a.samples.len() != b.samples.len()
    {
        return Err(ProbeError::Unavailable(
            "native sample rate, channel layout or length differs",
        ));
    }
    let stride = a.layout.len();
    let mut rows = Vec::new();
    for channel in 0..stride {
        let stats = offsets(
            a.samples
                .chunks_exact(stride)
                .zip(b.samples.chunks_exact(stride))
                .map(|(x, y)| f64::from(y[channel]) - f64::from(x[channel])),
        )?;
        rows.push(json!({"channel":channel,"speaker":a.layout.label(channel),"difference":stats}));
    }
    let mut report = Report::new(
        "compare.audio",
        Some(s.left),
        json!({"from_us":range.start,"to_us":range.end,
        "left_track":left.track_id,"right_track":right.track_id, "left_record":left.id,"right_record":right.id}),
        json!({"measurement":"native_f32","sample_rate":a.sample_rate,"rows":rows}),
    );
    audio::decode::describe_pcm(&mut report.data, "left_pcm_scope", left);
    audio::decode::describe_pcm(&mut report.data, "right_pcm_scope", right);
    Ok(report)
}
