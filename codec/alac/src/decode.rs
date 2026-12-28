//! Reconstruct exactly one independent ALAC packet. Predictor coefficients
//! adapt within one coded channel and never survive into the next packet.
use crate::{
    AlacError, AudioData, ChannelMix, Compressed, ElementBody, Packet, PredictionMode, Predictor,
    audio::DIFFERENCE_ORDER,
};

/// The predictor is a fixed-width signed recurrence. Keep the low
/// precision bits even when adding two perfectly legal deltas wraps.
fn narrow(value: i32, precision: u8) -> i32 {
    let padding = i32::BITS - u32::from(precision);
    (value << padding) >> padding
}

fn integrate(data: &mut [i32], precision: u8) {
    for i in 1..data.len() {
        data[i] = narrow(data[i].wrapping_add(data[i - 1]), precision);
    }
}

/// Apple dp_dec.c, unpc_block. The predictor uses the oldest sample as
/// its origin and adapts coefficients from oldest to newest. Coefficients
/// arrive in the opposite order, so pair them with history once here.
fn predict(data: &mut [i32], predictor: &Predictor, precision: u8) {
    if predictor.mode() == PredictionMode::Differences {
        integrate(data, precision);
    }
    let order = predictor.coefficients().len();
    match order {
        0 => return,
        DIFFERENCE_ORDER => return integrate(data, precision),
        _ => {}
    }

    let warm_up = data.len().min(order + 1);
    integrate(&mut data[..warm_up], precision);
    let shift = predictor.quantization();
    let rounding = 1i32 << (shift - 1);
    let mut taps = [0i16; DIFFERENCE_ORDER];
    let taps = &mut taps[..order];
    for (dst, &initial) in taps.iter_mut().zip(predictor.coefficients().iter().rev()) {
        *dst = initial;
    }
    for i in warm_up..data.len() {
        let base = data[i - order - 1];
        let (before, current) = data.split_at_mut(i);
        let history = &before[i - order..];
        // The reference predictor accumulates in 32 bits. These wraps and
        // the signed right shift are part of the codec's integer arithmetic.
        let sum = history
            .iter()
            .zip(taps.iter())
            .fold(rounding, |sum, (&v, &tap)| {
                sum.wrapping_add(v.wrapping_sub(base).wrapping_mul(i32::from(tap)))
            });
        let error = current[0];
        current[0] = narrow(
            base.wrapping_add(sum >> shift).wrapping_add(error),
            precision,
        );
        if error == 0 {
            continue;
        }
        let direction = error.signum();
        let mut remaining = error;
        for (j, (&v, tap)) in history.iter().zip(taps.iter_mut()).enumerate() {
            let delta = base.wrapping_sub(v);
            let step = delta.signum() * direction;
            *tap = tap.wrapping_sub(step as i16);
            let correction = delta.wrapping_mul(step) >> shift;
            remaining = remaining.wrapping_sub(correction.wrapping_mul(j as i32 + 1));
            if remaining.signum() != direction {
                break;
            }
        }
    }
}

impl Compressed {
    fn reconstruct(&self, planes: &mut [Vec<i32>; 2], count: usize) {
        for ((plane, stream), predictor) in planes
            .iter_mut()
            .zip(self.residuals())
            .zip(self.predictors())
        {
            plane.clear();
            plane.reserve_exact(count);
            plane.extend(stream.errors());
            predict(plane, predictor, self.precision());
        }
    }

    fn unmix(&self, planes: &[Vec<i32>; 2], sample: usize) -> [i64; 2] {
        let first = i64::from(planes[0][sample]);
        if self.predictors().len() == 1 {
            return [first, 0];
        }
        let second = i64::from(planes[1][sample]);
        match self.channel_mix() {
            ChannelMix::Independent => return [first, second],
            ChannelMix::LeftDifference => return [first, first - second],
            ChannelMix::WeightedDifference => {}
        }
        // Apple matrix_dec.c. The side channel may be negative. Undo
        // the matrix before restoring the original channels' low bits.
        let right = first - ((i64::from(self.mix_weight()) * second) >> self.mix_shift());
        [right + second, right]
    }
}

impl Packet {
    /// Interleaved, unscaled signed PCM in the transmitted channel order.
    /// Use the cookie's layout, if present, for speaker labels. No caller
    /// can observe a partial block if reconstruction fails.
    pub fn decode_pcm(&self) -> Result<Vec<i32>, AlacError> {
        let depth = self.config().bit_depth.get();
        let limit = 1i64 << (depth - 1);
        let channels = usize::from(self.config().num_channels.get());
        let count = self.samples_per_channel() as usize;
        // The packet parser bounds both dimensions before allocating.
        let mut pcm = vec![0; channels * count];
        let mut planes = [Vec::new(), Vec::new()];
        let mut offset = 0;
        for element in self.elements() {
            let ElementBody::Audio(audio) = element.body() else {
                continue;
            };
            let width = usize::from(element.kind().channels());
            match audio.data() {
                AudioData::Verbatim(raw) => {
                    for (dst, src) in pcm
                        .chunks_exact_mut(channels)
                        .zip(raw.values().chunks_exact(width))
                    {
                        dst[offset..offset + width].copy_from_slice(src);
                    }
                }
                AudioData::Compressed(data) => {
                    data.reconstruct(&mut planes, count);
                    let shift = audio.shifted_bytes().bits();
                    for (sample, dst) in pcm.chunks_exact_mut(channels).enumerate() {
                        let pair = data.unmix(&planes, sample);
                        for (lane, high) in pair.into_iter().take(width).enumerate() {
                            let low = if shift == 0 {
                                0
                            } else {
                                data.low_bits()[sample * width + lane]
                            };
                            let value = (high << shift) | i64::from(low);
                            let channel = offset + lane;
                            if !(-limit..limit).contains(&value) {
                                return Err(AlacError::PcmRange {
                                    channel: channel as u8,
                                    sample: sample as u32,
                                    depth,
                                });
                            }
                            dst[channel] = value as i32;
                        }
                    }
                }
            }
            offset += width;
        }
        Ok(pcm)
    }
}
