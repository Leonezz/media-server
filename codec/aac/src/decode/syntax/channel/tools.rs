//! Pulse escapes (§4.6.3.3) and temporal noise shaping (§4.6.9).

use std::f64::consts::PI;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{DecodeError, Input, WindowInfo, WindowSequence};
use crate::decode::TnsFilter;

#[derive(WireSchema)]
#[wire(id = "channel_tools")]
#[wire_transient(number_pulse)]
#[wire_transient(pulse_start_sfb)]
#[wire_scope(pulse)]
#[wire_transient(pulse_offset)]
#[wire_transient(pulse_amp)]
#[wire_computed(line)]
#[wire_scope(window)]
#[wire_transient(n_filt)]
#[wire_transient(coef_res)]
#[wire_scope(filter)]
#[wire_transient(length)]
#[wire_transient(order)]
#[wire_transient(direction)]
#[wire_transient(coef_compress)]
#[wire_scope(coefficient)]
#[wire_transient(coef)]
#[wire_computed(reflection)]
#[wire_computed(start_line)]
#[wire_computed(end_line)]
struct Fields;

pub(super) struct Pulse {
    line: usize,
    amplitude: i16,
    bit: usize,
}

impl Pulse {
    pub(super) fn apply(&self, quantized: &mut [i16]) -> Result<(), DecodeError> {
        let line = &mut quantized[self.line];
        *line += if *line > 0 {
            self.amplitude
        } else {
            -self.amplitude
        };
        if line.abs() > 8191 {
            return Err(DecodeError::Invalid {
                field: "pulse_amp",
                bit: self.bit,
                value: i64::from(*line),
            });
        }
        Ok(())
    }
}

pub(super) fn pulses(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    info: &WindowInfo,
) -> Result<Vec<Pulse>, DecodeError> {
    let f = &Fields::F;
    let count = input.read(b, f.number_pulse, 2)? + 1;
    let band = input.read(b, f.pulse_start_sfb, 6)?;
    if usize::from(band) >= info.max_sfb {
        return Err(input.invalid(b, f.pulse_start_sfb, input.pos - 6, band));
    }
    let mut line = info.bands.offset(usize::from(band));
    let mut pulses = Vec::with_capacity(usize::from(count));
    for i in 0..count {
        let pulse = b.scope_indexed(f.pulse, i.into(), |b| {
            let delta = input.read(b, f.pulse_offset, 5)?;
            line += usize::from(delta);
            if line >= info.bands.offset(info.max_sfb) {
                return Err(input.invalid(b, f.pulse_offset, input.pos - 5, delta));
            }
            b.computed(f.line, || (SyntaxValue::UInt(line as u64), None));
            let bit = input.pos;
            let amplitude = i16::from(input.read(b, f.pulse_amp, 4)?);
            Ok(Pulse {
                line,
                amplitude,
                bit,
            })
        })?;
        pulses.push(pulse);
    }
    Ok(pulses)
}

pub(super) fn tns(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    info: &WindowInfo,
) -> Result<Vec<TnsFilter>, DecodeError> {
    let f = &Fields::F;
    let short = info.sequence == WindowSequence::EightShort;
    let limit = info.max_sfb.min(info.bands.tns_limit);
    let mut filters = Vec::new();
    for window in 0..if short { 8u8 } else { 1 } {
        b.scope_indexed(f.window, window.into(), |b| {
            let count = input.read(b, f.n_filt, if short { 1 } else { 2 })?;
            if count == 0 {
                return Ok(());
            }
            let resolution = 3 + u32::from(input.flag(b, f.coef_res)?);
            let mut bottom = info.bands.count();
            let line = |band: usize| {
                usize::from(window) * info.bands.lines + info.bands.offset(band.min(limit))
            };
            for filter in 0..count {
                b.scope_indexed(f.filter, filter.into(), |b| {
                    let start = input.pos;
                    let length = input.read(b, f.length, if short { 4 } else { 6 })?;
                    let top = bottom;
                    bottom = bottom.saturating_sub(usize::from(length));
                    let lines = line(bottom)..line(top);
                    let offset = input.pos;
                    let order = input.read(b, f.order, if short { 3 } else { 5 })?;
                    if order > 12 {
                        return Err(input.invalid(b, f.order, offset, order));
                    }
                    let (reverse, coefficients) = if order == 0 {
                        (false, Vec::new())
                    } else {
                        let reverse = input.flag(b, f.direction)?;
                        let compress = input.flag(b, f.coef_compress)?;
                        (reverse, lpc(b, input, order, resolution, compress)?)
                    };
                    b.computed(f.start_line, || {
                        (SyntaxValue::UInt(lines.start as u64), None)
                    });
                    b.computed(f.end_line, || (SyntaxValue::UInt(lines.end as u64), None));
                    filters.push(TnsFilter {
                        window,
                        bits: start..input.pos,
                        lines,
                        reverse,
                        coefficients,
                    });
                    Ok(())
                })?;
            }
            Ok::<_, DecodeError>(())
        })?;
    }
    Ok(filters)
}

fn lpc(
    b: &mut impl BitCursor,
    input: &mut Input<'_>,
    order: u8,
    resolution: u32,
    compress: bool,
) -> Result<Vec<f32>, DecodeError> {
    let f = &Fields::F;
    let width = resolution - u32::from(compress);
    let mut coefficients = [0.; 12];
    for i in 0..usize::from(order) {
        let k = b.scope_indexed(f.coefficient, i as u32, |b| {
            let value = b.signed_bits(f.coef, width)?;
            input.pos += width as usize;
            let divisor = (1u32 << resolution) as f64 + if value < 0 { 1. } else { -1. };
            let reflection = (PI * value as f64 / divisor).sin();
            b.computed(f.reflection, || (SyntaxValue::Float(reflection), None));
            Ok::<_, DecodeError>(reflection)
        })?;
        let previous = coefficients;
        for j in 0..i {
            coefficients[j] += k * previous[i - j - 1];
        }
        coefficients[i] = k;
    }
    Ok(coefficients[..usize::from(order)]
        .iter()
        .map(|&v| v as f32)
        .collect())
}
