//! Pulse escapes (§4.6.3.3) and temporal noise shaping (§4.6.9).

use std::f64::consts::PI;

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{DecodeError, Input, WindowInfo, WindowSequence};
use crate::decode::TnsFilter;

wire_codec::value_table! {
    TnsResolution, "aac.tns.coef_res", media_standards::ISO_14496_3_2019, "4.6.9",
    [
        (Exact(0), Assigned, "3 bits", "Quantize reflection coefficients with three bits before compression."),
        (Exact(1), Assigned, "4 bits", "Quantize reflection coefficients with four bits before compression."),
    ]
}

/// Syntax elements of pulse_data() and tns_data() channel tools.
#[derive(WireSchema)]
#[wire(
    id = "channel_tools",
    spec = media_standards::ISO_14496_3_2019,
    syntax = "4.4.2",
    semantics = "4.5.2"
)]
#[wire_transient(
    number_pulse,
    domain = Numeric,
    clause = "4.6.3",
    note = "Actual pulse count is value + 1 (1 to 4 pulses).",
    doc = "2-bit number of pulse escape corrections minus 1."
)]
#[wire_transient(
    pulse_start_sfb,
    domain = Numeric,
    clause = "4.6.3",
    constraint = "4.6.3",
    note = "Must be strictly less than max_sfb.",
    doc = "6-bit starting scalefactor band index from whose first spectral line pulse offsets accumulate."
)]
#[wire_scope(pulse, clause = "4.6.3", doc = "One pulse offset and amplitude pair.")]
#[wire_transient(
    pulse_offset,
    domain = Numeric,
    clause = "4.6.3",
    unit = "lines",
    doc = "5-bit nonnegative spectral-line offset added cumulatively from the prior pulse position."
)]
#[wire_transient(
    pulse_amp,
    domain = Numeric,
    clause = "4.6.3",
    doc = "4-bit magnitude added to (or subtracted from when negative) the quantized spectral line at the pulse index."
)]
#[wire_computed(
    line,
    domain = Numeric,
    clause = "4.6.3",
    unit = "lines",
    doc = "Target spectral line index for this pulse, initialized at swb_offset[pulse_start_sfb] and accumulated by adding each pulse_offset."
)]
#[wire_scope(
    window,
    clause = "4.6.9",
    doc = "One transform window's TNS filter list (1 for long, 8 for EIGHT_SHORT)."
)]
#[wire_transient(
    n_filt,
    domain = Numeric,
    clause = "4.6.9",
    note = "1 bit for EIGHT_SHORT, 2 bits for long windows.",
    doc = "Number of TNS prediction filters applied to this transform window."
)]
#[wire_transient(
    coef_res,
    values = TnsResolution,
    clause = "4.6.9",
    note = "0 selects 3-bit resolution, 1 selects 4-bit resolution.",
    doc = "1-bit TNS reflection-coefficient quantization resolution selector."
)]
#[wire_scope(filter, clause = "4.6.9", doc = "One TNS filter specification.")]
#[wire_transient(
    length,
    domain = Numeric,
    clause = "4.6.9",
    unit = "bands",
    note = "4 bits for EIGHT_SHORT, 6 bits for long windows.",
    doc = "Span of this TNS filter in scalefactor bands counted downward from the prior filter's bottom band."
)]
#[wire_transient(
    order,
    domain = Numeric,
    clause = "4.6.9",
    constraint = "4.6.9",
    note = "3 bits for EIGHT_SHORT, 5 bits for long windows; max 12 for AAC-LC.",
    doc = "LPC filter order (number of reflection coefficients) for this TNS filter."
)]
#[wire_transient(
    direction,
    domain = Flag,
    clause = "4.6.9",
    doc = "1-bit TNS filtering direction: 0 filters upward in frequency, 1 filters downward."
)]
#[wire_transient(
    coef_compress,
    domain = Flag,
    clause = "4.6.9",
    doc = "1-bit flag reducing each transmitted TNS coefficient width by 1 bit (resolution - coef_compress)."
)]
#[wire_scope(
    coefficient,
    clause = "4.6.9",
    doc = "One quantized TNS reflection coefficient."
)]
#[wire_transient(
    coef,
    domain = Numeric,
    clause = "4.6.9",
    doc = "Signed (resolution - coef_compress)-bit quantized index of a TNS reflection coefficient."
)]
#[wire_computed(
    reflection,
    domain = Numeric,
    clause = "4.6.9",
    doc = "Dequantized TNS reflection coefficient k_i = sin(pi * coef / (2^resolution + sign_adj)), where sign_adj is +1 for coef < 0 and -1 otherwise, before Levinson-Durbin conversion to LPC taps."
)]
#[wire_computed(
    start_line,
    domain = Numeric,
    clause = "4.6.9",
    unit = "lines",
    doc = "Inclusive starting spectral line index of this TNS filter region in the channel buffer, derived from window base plus clamped bottom band offset."
)]
#[wire_computed(
    end_line,
    domain = Numeric,
    clause = "4.6.9",
    unit = "lines",
    doc = "Exclusive ending spectral line index of this TNS filter region in the channel buffer, derived from window base plus clamped top band offset."
)]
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
