//! Integer PCM reconstruction. Syntax validation, source ranges and frame
//! boundaries belong to the wire types, so an isolated frame can be replayed
//! without carrying a predictor history from the preceding frame.
use crate::{ChannelAssignment, FlacError, Frame, FrameBoundary, Prediction, Samples};

// RFC 9639 §9.2.5 Table 20, newest prior sample first.
const FIXED: [&[i16]; 5] = [&[], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];

fn fits(value: i64, width: u8) -> bool {
    let limit = 1i64 << (width - 1);
    (-limit..limit).contains(&value)
}

fn predict(
    data: &Prediction,
    channel: u8,
    precision: u8,
    decoded: &mut Vec<i64>,
) -> Result<(), FlacError> {
    let order = data.warm_up().len();
    let (coefficients, shift) = match data.linear() {
        Some(lpc) => (lpc.coefficients(), lpc.right_shift()),
        None => (FIXED[order], 0),
    };
    decoded.extend_from_slice(data.warm_up());
    for &residual in data.residual().values() {
        // At most 32 products of a signed 33-bit sample and signed 15-bit
        // coefficient. Check each result before using it in the next dot
        // product, so malformed predictions cannot grow beyond this bound.
        let previous = &decoded[decoded.len() - order..];
        let sum = coefficients
            .iter()
            .zip(previous.iter().rev())
            .map(|(&coefficient, &sample)| i64::from(coefficient) * sample)
            .sum::<i64>();
        let value = (sum >> shift) + i64::from(residual);
        if !fits(value, precision) {
            return Err(FlacError::PredictionOverflow {
                channel,
                sample: decoded.len() as u16,
                precision,
            });
        }
        decoded.push(value);
    }
    Ok(())
}

impl Frame {
    fn reconstruct_channel(&self, channel: u8, buffer: &mut Vec<i64>) -> Result<(), FlacError> {
        let subframe = &self.subframes()[usize::from(channel)];
        let assignment = self.header().channel_assignment();
        let precision = assignment.channel_bits(channel, self.stream_info().bits_per_sample());
        let count = usize::from(self.header().block_size());
        buffer.clear();
        let wasted = subframe.wasted_bits();
        match subframe.samples() {
            Samples::Constant(value) => buffer.resize(count, *value),
            Samples::Verbatim(values) => buffer.extend_from_slice(values),
            Samples::Predicted(data) => predict(data, channel, precision - wasted, buffer)?,
        }
        // RFC 9639 §9.2.2. Restore each subframe's omitted low bits before
        // combining channels, including on a side channel wider than the PCM.
        if wasted != 0 {
            for value in buffer {
                *value <<= wasted;
            }
        }
        Ok(())
    }

    /// Interleaved, signed, unscaled integer PCM in RFC 9639 Table 16
    /// channel order. Only fixed-format audio with a checked frame position
    /// is eligible. Failed reconstruction never publishes a partial block.
    pub fn decode_pcm(&self, boundary: FrameBoundary) -> Result<Vec<i32>, FlacError> {
        self.sample_range(boundary)?;
        match self.header().channel_assignment() {
            ChannelAssignment::LeftSide => self.stereo(|left, side| [left, left - side]),
            ChannelAssignment::SideRight => self.stereo(|side, right| [side + right, right]),
            ChannelAssignment::MidSide => self.stereo(|mid, side| {
                // Mid is floor((L+R)/2). Use arithmetic shift for odd
                // negative differences to recover the discarded low bit.
                let right = mid - (side >> 1);
                [side + right, right]
            }),
            assignment => self.independent(assignment.channels()),
        }
    }

    fn independent(&self, channels: u8) -> Result<Vec<i32>, FlacError> {
        let count = usize::from(self.header().block_size());
        // The frame grammar bounds this allocation to 65535 × 8 samples.
        let mut pcm = vec![0; count * usize::from(channels)];
        let mut plane = Vec::with_capacity(count);
        for channel in 0..channels {
            self.reconstruct_channel(channel, &mut plane)?;
            for (dst, &value) in pcm.chunks_exact_mut(channels.into()).zip(&plane) {
                // Independent subframes are bounded to the PCM precision.
                dst[usize::from(channel)] = value as i32;
            }
        }
        Ok(pcm)
    }

    fn stereo(&self, inverse: impl Fn(i64, i64) -> [i64; 2]) -> Result<Vec<i32>, FlacError> {
        let precision = self.stream_info().bits_per_sample();
        let count = usize::from(self.header().block_size());
        let mut first = Vec::with_capacity(count);
        let mut second = Vec::with_capacity(count);
        self.reconstruct_channel(0, &mut first)?;
        self.reconstruct_channel(1, &mut second)?;
        let mut pcm = Vec::with_capacity(count * 2);
        for (sample, (a, b)) in first.into_iter().zip(second).enumerate() {
            for (channel, value) in inverse(a, b).into_iter().enumerate() {
                if !fits(value, precision) {
                    return Err(FlacError::StereoOverflow {
                        channel: channel as u8,
                        sample: sample as u16,
                        precision,
                    });
                }
                pcm.push(value as i32);
            }
        }
        Ok(pcm)
    }
}
