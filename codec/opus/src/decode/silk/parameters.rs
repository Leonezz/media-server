//! SILK channel parameters in entropy decoding order (RFC 6716 §4.2.7).

use super::{
    DecodeError, Layout, RangeDecoder, SilkFrameTrace, SilkSignal, SilkSubframeTrace, SilkSymbols,
    excitation::Excitation,
    predictor::{Coefficients, Predictor},
    tables,
};

#[derive(Clone, Default)]
pub(super) struct History {
    last_gain: Option<u8>,
    pitch: Option<i16>,
    nlsf: Option<Coefficients>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Gain {
    log: u8,
    pub(super) linear: i32,
}

impl Gain {
    fn new(log: u8) -> Self {
        let exponent = ((0x1d1c71 * i32::from(log)) >> 16) + 2090;
        let base = 1 << (exponent >> 7);
        let f = exponent & 127;
        let linear = base + (f + ((-174 * f * (128 - f)) >> 16)) * (base >> 7);
        Self { log, linear }
    }
}

fn read_gains(
    rd: &mut RangeDecoder<'_>,
    signal: SilkSignal,
    gains: &mut [Gain],
    previous: &mut Option<u8>,
    conditional: bool,
) -> Result<(), DecodeError> {
    for (i, gain) in gains.iter_mut().enumerate() {
        let log = if i == 0 && !conditional {
            rd.field(SilkSymbols::F.gain_msb);
            let high = rd.cdf(&tables::GAIN_MSB[signal as usize])?;
            rd.field(SilkSymbols::F.gain_lsb);
            let low = rd.cdf(&[32; 8])?;
            let index = (high * 8 + low) as u8;
            index.max(previous.unwrap_or(0).saturating_sub(16))
        } else {
            let last = previous.ok_or(DecodeError::Invalid("missing SILK gain reference"))?;
            rd.field(SilkSymbols::F.delta_gain_index);
            let delta = rd.cdf(&tables::DELTA_GAIN)? as i32;
            (2 * delta - 16)
                .max(i32::from(last) + delta - 4)
                .clamp(0, 63) as u8
        };
        *gain = Gain::new(log);
        *previous = Some(log);
    }
    Ok(())
}

decoder_table! {
    LtpScale, "opus.silk.ltp_scale_index", "4.2.7.6.3", LTP_SCALE_Q14: [i16; 3],
    [
        (0, 15565, "Q14 LTP state gain of approximately 0.95, also the default."),
        (1, 12288, "Q14 LTP state gain of 0.75."),
        (2, 8192, "Q14 LTP state gain of 0.5."),
    ]
}

pub(super) struct Pitch {
    base: i16,
    periodicity: u8,
    pub(super) lags: [u16; 4],
    pub(super) filters: [[i8; 5]; 4],
    pub(super) scale: i16,
}

impl Pitch {
    fn read(
        rd: &mut RangeDecoder<'_>,
        layout: Layout,
        prior_lag: Option<i16>,
        has_scale: bool,
    ) -> Result<Self, DecodeError> {
        let khz = layout.khz as i16;
        let low = tables::PITCH_LOW[layout.khz / 4 - 2];
        let relative = if let Some(prior) = prior_lag {
            rd.field(SilkSymbols::F.delta_lag_index);
            let delta = rd.cdf(&tables::PITCH_DELTA)?;
            (delta > 0).then_some(prior + delta as i16 - 9)
        } else {
            None
        };
        // Preserve the unclamped base for the next relative lag.
        let base = if let Some(value) = relative {
            value
        } else {
            rd.field(SilkSymbols::F.lag_high);
            let coarse = rd.cdf(&tables::PITCH_HIGH)?;
            rd.field(SilkSymbols::F.lag_low);
            (coarse * low.len() + rd.cdf(low)?) as i16 + khz * 2
        };
        let book = 2 * usize::from(khz != 8) + usize::from(layout.subframes == 4);
        rd.field(SilkSymbols::F.pitch_contour);
        let contour = rd.cdf(tables::CONTOUR[book])?;
        let offsets: &[i8] = match book {
            0 => &tables::CONTOUR_NB_10[contour],
            1 => &tables::CONTOUR_NB_20[contour],
            2 => &tables::CONTOUR_MB_WB_10[contour],
            _ => &tables::CONTOUR_MB_WB_20[contour],
        };
        let mut lags = [0; 4];
        for (lag, &offset) in lags.iter_mut().zip(offsets) {
            *lag = (base + i16::from(offset)).clamp(2 * khz, 18 * khz) as u16;
        }

        rd.field(SilkSymbols::F.periodicity_index);
        let periodicity = rd.cdf(&tables::PERIODICITY)?;
        let mut filters = [[0; 5]; 4];
        for filter in &mut filters[..layout.subframes] {
            rd.field(SilkSymbols::F.ltp_filter_index);
            let index = rd.cdf(tables::LTP_FILTER[periodicity])?;
            *filter = match periodicity {
                0 => tables::LTP_0_Q7[index],
                1 => tables::LTP_1_Q7[index],
                _ => tables::LTP_2_Q7[index],
            };
        }
        let scale = if has_scale {
            rd.field(SilkSymbols::F.ltp_scale_index);
            LTP_SCALE_Q14[rd.cdf(&tables::LTP_SCALE)?]
        } else {
            LTP_SCALE_Q14[0]
        };
        Ok(Self {
            base,
            periodicity: periodicity as u8,
            lags,
            filters,
            scale,
        })
    }
}

pub(super) struct Header {
    pub(super) index: usize,
    pub(super) channel: usize,
    pub(super) vad: bool,
    pub(super) lbrr: bool,
    pub(super) conditional: bool,
    pub(super) weights: Option<[i16; 2]>,
    pub(super) mid_only: bool,
    pub(super) start_q3: u32,
}

pub(super) struct Frame {
    pub(super) layout: Layout,
    signal: SilkSignal,
    high_offset: bool,
    pub(super) gains: [Gain; 4],
    pub(super) predictor: Predictor,
    pub(super) pitch: Option<Pitch>,
    pub(super) excitation: Excitation,
}

impl Frame {
    pub(super) fn read(
        rd: &mut RangeDecoder<'_>,
        layout: Layout,
        header: &Header,
        history: &mut History,
    ) -> Result<Self, DecodeError> {
        rd.field(SilkSymbols::F.frame_type);
        let symbol = if header.vad {
            rd.cdf(&[0, 0, 24, 74, 148, 10])?
        } else {
            rd.cdf(&[26, 230])?
        };
        let signal = match symbol / 2 {
            0 => SilkSignal::Inactive,
            1 => SilkSignal::Unvoiced,
            _ => SilkSignal::Voiced,
        };
        let high_offset = symbol & 1 != 0;
        let mut gains = [Gain::default(); 4];
        read_gains(
            rd,
            signal,
            &mut gains[..layout.subframes],
            &mut history.last_gain,
            header.conditional,
        )?;
        let predictor = Predictor::read(
            rd,
            layout.khz == 16,
            signal == SilkSignal::Voiced,
            layout.subframes == 4,
            history.nlsf.as_ref(),
        )?;
        let pitch = if signal == SilkSignal::Voiced {
            let previous = if header.conditional {
                history.pitch
            } else {
                None
            };
            // The side stream can restart mid-packet with independent gains
            // and lag, but still omits the scale (§4.2.7.6.3).
            let scale = header.index == 0 || (header.lbrr && !header.conditional);
            Some(Pitch::read(rd, layout, previous, scale)?)
        } else {
            None
        };
        let excitation = Excitation::read(rd, signal, high_offset, layout.samples())?;
        history.nlsf = Some(predictor.nlsf);
        history.pitch = pitch.as_ref().map(|pitch| pitch.base);
        Ok(Self {
            layout,
            signal,
            high_offset,
            gains,
            predictor,
            pitch,
            excitation,
        })
    }

    pub(super) fn trace(&self, header: Header, end_q3: u32) -> SilkFrameTrace {
        let predictor = &self.predictor;
        let pitch = self.pitch.as_ref();
        let n = self.layout.subframe_samples();
        let order = self.layout.order();
        let blocks = self.layout.samples().div_ceil(16);
        let subframes = (0..self.layout.subframes)
            .map(|s| {
                let samples = s * n..(s + 1) * n;
                SilkSubframeTrace {
                    log_gain: self.gains[s].log,
                    gain_q16: self.gains[s].linear,
                    pitch_lag: pitch.map(|p| p.lags[s]),
                    ltp_q7: pitch.map(|p| p.filters[s]),
                    lpc_q12: predictor.taps(s, order).to_vec(),
                    pulses: self.excitation.levels[samples.clone()].to_vec(),
                    excitation_q23: self.excitation.samples[samples].to_vec(),
                }
            })
            .collect();
        SilkFrameTrace {
            index: header.index as u8,
            channel: header.channel as u8,
            lbrr: header.lbrr,
            vad: header.vad,
            stereo_weights_q13: header.weights,
            mid_only: header.mid_only,
            signal: self.signal,
            high_offset: self.high_offset,
            seed: self.excitation.seed,
            rate_level: self.excitation.rate,
            shell_pulses: self.excitation.counts[..blocks].to_vec(),
            shell_extra_bits: self.excitation.extra[..blocks].to_vec(),
            nlsf_stage1: predictor.index,
            nlsf_residual: predictor.residual[..order].to_vec(),
            nlsf_q15: predictor.nlsf[..order].to_vec(),
            coded_interpolation_q2: predictor.coded_interpolation,
            interpolation_q2: predictor.interpolation,
            pitch_base: pitch.map(|p| p.base),
            periodicity: pitch.map(|p| p.periodicity),
            ltp_scale_q14: pitch.map(|p| p.scale),
            subframes,
            bits_q3: header.start_q3..end_q3,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantizer_endpoints() {
        assert_eq!(Gain::new(0).linear, 81_920);
        assert_eq!(Gain::new(63).linear, 1_686_110_208);
        for i in 1..64 {
            assert!(Gain::new(i).linear > Gain::new(i - 1).linear);
        }
    }
}
