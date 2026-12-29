//! AAC SSR, ISO/IEC 14496-3 §§4.6.11–12. Apply gain compensation
//! in subband time, before overlapping the eight short windows.

mod ipqf;

use super::{
    ChannelEvidence, Complex64, Context, DecodeError, Origin, Overlap, SynthesisMode, Transform,
    WindowSequence, WindowShape, left_shape, switched_ramp, window_long,
};
use crate::decode::{SsrGainWindow, SsrLocation};

const BANDS: usize = 4;
pub(super) const LONG: usize = 256;
pub(super) const SHORT: usize = LONG / 8;

pub(super) struct History {
    // PFMD is the last fragment, even when the next block has max_band=0.
    last: Vec<SsrGainWindow>,
    tail: Tail,
}

enum Tail {
    Ready,
    Incomplete,
}

pub(super) fn synthesize(
    ch: &ChannelEvidence,
    previous: Option<&Overlap>,
    initial: Option<WindowShape>,
    origin: Origin,
    mode: SynthesisMode,
) -> Result<(Vec<f32>, Vec<f32>, History), DecodeError> {
    let prior = previous.map(|state| match &state.context {
        Context::Ssr(history) => history,
        _ => unreachable!("filterbank fixed by the stream configuration"),
    });
    let missing = prior.is_none() && matches!(origin, Origin::AfterLoss);
    if mode != SynthesisMode::Preroll
        && (missing || prior.is_some_and(|p| matches!(p.tail, Tail::Incomplete)))
    {
        return Err(DecodeError::MissingOverlap);
    }
    // A long left half of unknown shape or gain can still reach the first
    // 92 samples of the following block via the synthesis filter. A short
    // left ramp ends early enough to leave the next tail fully determined.
    let tail = if missing
        && matches!(
            ch.window_sequence,
            WindowSequence::OnlyLong | WindowSequence::LongStart
        ) {
        Tail::Incomplete
    } else {
        Tail::Ready
    };
    let short = ch.window_sequence == WindowSequence::EightShort;
    let n = if short { SHORT } else { LONG };
    let plan = Transform::for_size(n);
    let left = left_shape(ch, previous, initial);
    let mut bands = [[0.; 2 * LONG]; BANDS];
    let mut imdct = Vec::new();
    if mode == SynthesisMode::Analyze {
        imdct.reserve_exact(2 * ch.spectrum.len());
    }
    let mut spectrum = [0.; LONG];
    let mut raw = [0.; 2 * LONG];
    let mut scratch = [Complex64::default(); LONG];
    let mut last = Vec::new();
    for (band, signal) in bands.iter_mut().enumerate() {
        let controlled = band.checked_sub(1);
        let gains = controlled
            .and_then(|i| ch.gain_control.as_ref()?.bands.get(i))
            .map_or(&[][..], |b| b.windows.as_slice());
        let mut prev = controlled.and_then(|i| prior?.last.get(i));
        for (w, window) in ch.spectrum.chunks_exact(BANDS * n).enumerate() {
            // Odd PQF bands have reversed frequency order within each
            // window. Preserve the inspector's original spectral indices.
            let spectrum = &mut spectrum[..n];
            spectrum.copy_from_slice(&window[band * n..(band + 1) * n]);
            if band % 2 != 0 {
                spectrum.reverse();
            }
            let raw = &mut raw[..2 * n];
            plan.inverse(spectrum, raw, &mut scratch[..n]);
            if mode == SynthesisMode::Analyze {
                imdct.extend_from_slice(raw);
            }
            if short {
                let mut time = [0.; 2 * SHORT];
                let shape = if w == 0 { left } else { ch.window_shape };
                plan.window_short(raw, shape, ch.window_shape, |j, v| time[j] = v);
                let current = gains.get(w);
                let scale = compensate(&mut time[SHORT..], current, 1.);
                compensate(&mut time[..SHORT], prev, scale);
                prev = current;
                let start = switched_ramp(LONG).start + w * SHORT;
                for (dst, sample) in signal[start..].iter_mut().zip(time) {
                    *dst += sample;
                }
            } else {
                window_long(
                    super::Windowing::Standard(ch.window_sequence),
                    left,
                    ch.window_shape,
                    signal,
                    |i| raw[i],
                );
                compensate_long(signal, ch.window_sequence, prev, gains);
            }
        }
        if let Some(fragment) = gains.last() {
            last.push(fragment.clone());
        }
    }
    Ok((imdct, ipqf::synthesize(&bands), History { last, tail }))
}

fn compensate_long(
    signal: &mut [f32; 2 * LONG],
    sequence: WindowSequence,
    previous: Option<&SsrGainWindow>,
    gains: &[SsrGainWindow],
) {
    let ramp = switched_ramp(LONG);
    match sequence {
        WindowSequence::OnlyLong => {
            let lead = compensate(&mut signal[LONG..], gains.first(), 1.);
            compensate(&mut signal[..LONG], previous, lead);
        }
        WindowSequence::LongStart => {
            let flat_end = LONG + ramp.start;
            let lead = compensate(&mut signal[flat_end..LONG + ramp.end], gains.get(1), 1.);
            let lead = compensate(&mut signal[LONG..flat_end], gains.first(), lead);
            compensate(&mut signal[..LONG], previous, lead);
        }
        WindowSequence::LongStop => {
            let lead = compensate(&mut signal[LONG..], gains.get(1), 1.);
            let lead = compensate(&mut signal[ramp.end..LONG], gains.first(), lead);
            compensate(&mut signal[ramp], previous, lead);
        }
        WindowSequence::EightShort => unreachable!("short gains precede overlap-add"),
    }
}

// §4.6.12.3.2. Walk the changes backwards from the implicit final
// unity. Each location begins an eight-sample log-linear ramp to the
// next level. The initial inverse level also scales the region to its left.
fn compensate(samples: &mut [f32], fragment: Option<&SsrGainWindow>, scale: f32) -> f32 {
    const STEP: usize = SsrLocation::STEP;
    let changes = fragment.map_or(&[][..], |f| f.adjustments.as_slice());
    let mut end = samples.len();
    let mut next = 0.;
    for change in changes.iter().rev() {
        let start = change.aloccode.sample();
        let level = f32::from(change.alevcode.exponent());
        // Even if a stream jumps directly from a long to a short window,
        // consume only the part of the prior fragment inside this region.
        if start < end {
            let (ramp, flat) = samples[start..end].split_at_mut(STEP);
            for (j, value) in ramp.iter_mut().enumerate() {
                let exponent = level + (next - level) * j as f32 / STEP as f32;
                *value *= scale * (-exponent).exp2();
            }
            multiply(flat, scale * (-next).exp2());
            end = start;
        }
        next = level;
    }
    let lead = scale * (-next).exp2();
    multiply(&mut samples[..end], lead);
    lead
}

fn multiply(samples: &mut [f32], scale: f32) {
    if scale != 1. {
        for value in samples {
            *value *= scale;
        }
    }
}
