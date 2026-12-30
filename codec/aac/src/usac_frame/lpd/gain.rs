//! USAC ACELP joint gains and shaped innovation, ISO/IEC 23003-3:2020
//! Table 40 and §7.14.5. This step needs neither previous excitation
//! nor the gain-smoothing state of the synthesis filter.
use super::{AACCodecResult, AcelpSubframe, innovation::SAMPLES};
use wire_codec::{BitCursor, FieldSpec};

/// Two-bit mean excitation energy for one ACELP division.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcelpMeanEnergy(u8);

impl AcelpMeanEnergy {
    pub(super) fn read(b: &mut impl BitCursor, field: FieldSpec) -> AACCodecResult<Self> {
        Ok(Self(b.u8_bits(field, 2)?))
    }

    pub const fn db(self) -> u8 {
        const BASE_DB: u8 = 18;
        const STEP_DB: u8 = 12;
        BASE_DB + self.0 * STEP_DB
    }
}

impl From<AcelpMeanEnergy> for u8 {
    fn from(value: AcelpMeanEnergy) -> Self {
        value.0
    }
}

/// Seven-bit address of a joint adaptive gain and innovation correction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcelpGainIndex(u8);

impl AcelpGainIndex {
    const BITS: u32 = 7;
    pub(super) fn read(b: &mut impl BitCursor, field: FieldSpec) -> AACCodecResult<Self> {
        Ok(Self(b.u8_bits(field, Self::BITS)?))
    }

    pub const fn pitch_gain(self) -> f32 {
        CODEBOOK[self.0 as usize].pitch
    }

    /// Multiplier for the gain predicted from the shaped innovation.
    pub const fn correction(self) -> f32 {
        CODEBOOK[self.0 as usize].correction
    }
}

impl From<AcelpGainIndex> for u8 {
    fn from(index: AcelpGainIndex) -> Self {
        index.0
    }
}

/// The shaped fixed-codebook contribution before gain smoothing.
#[derive(Clone, Debug, PartialEq)]
pub struct AcelpInnovation {
    samples: [f32; SAMPLES],
    gain: f32,
    // Also used to estimate the voicing factor during synthesis.
    #[cfg(feature = "decode")]
    pub(crate) energy: f32,
}

impl AcelpInnovation {
    /// Pre-emphasized and pitch-sharpened vector, without gain.
    pub const fn samples(&self) -> &[f32; SAMPLES] {
        &self.samples
    }

    /// Linear fixed-codebook gain for this subframe.
    pub const fn gain(&self) -> f32 {
        self.gain
    }
}

impl AcelpSubframe {
    /// Use the mean energy from the enclosing ACELP division. Missing
    /// pitch on an unverified core clock also leaves the innovation unknown.
    pub fn innovation(&self, mean: AcelpMeanEnergy) -> Option<AcelpInnovation> {
        const TILT: f32 = 0.3;
        const SHARPENING: f32 = 0.85;
        const ENERGY_BIAS: f64 = 0.01;

        let delay = self.pitch_lag()?.rounded_samples();
        let mut samples = self.icb_index.excitation().map(f32::from);
        // Pre-emphasis uses the original preceding pulse. Sharpening
        // feeds back the already sharpened value at one pitch delay.
        for i in (1..SAMPLES).rev() {
            samples[i] -= TILT * samples[i - 1];
        }
        for i in delay..SAMPLES {
            samples[i] += SHARPENING * samples[i - delay];
        }

        let energy = ENERGY_BIAS + samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
        let rms = (energy / SAMPLES as f64).sqrt();
        let predicted = 10.0f64.powf(f64::from(mean.db()) / 20.0) / rms;
        let gain = (predicted * f64::from(self.gains.correction())) as f32;
        Some(AcelpInnovation {
            samples,
            gain,
            #[cfg(feature = "decode")]
            energy: energy as f32,
        })
    }
}

struct Gains {
    pitch: f32,
    correction: f32,
}

// Measured with the libxaac 2fbadd5 gain decoder at 30 dB and a unit
// predicted gain. All entries agree with FDK AAC 2.0.3 within one
// fixed-point step (2^-14 for pitch and 2^-11 for correction).
#[rustfmt::skip]
static CODEBOOK: [Gains; 1 << AcelpGainIndex::BITS] = [
    Gains { pitch: 0.012445, correction: 0.215546 },
    Gains { pitch: 0.028326, correction: 0.965442 },
    Gains { pitch: 0.053042, correction: 0.525819 },
    Gains { pitch: 0.065409, correction: 1.495322 },
    Gains { pitch: 0.078212, correction: 2.323725 },
    Gains { pitch: 0.100504, correction: 0.751276 },
    Gains { pitch: 0.112617, correction: 3.42753 },
    Gains { pitch: 0.113124, correction: 0.309583 },
    Gains { pitch: 0.121763, correction: 1.140685 },
    Gains { pitch: 0.143515, correction: 7.519609 },
    Gains { pitch: 0.16243, correction: 0.568752 },
    Gains { pitch: 0.16494, correction: 1.904113 },
    Gains { pitch: 0.165429, correction: 4.947562 },
    Gains { pitch: 0.194985, correction: 0.855463 },
    Gains { pitch: 0.213527, correction: 1.281019 },
    Gains { pitch: 0.223544, correction: 0.414672 },
    Gains { pitch: 0.243135, correction: 2.781766 },
    Gains { pitch: 0.25718, correction: 1.659565 },
    Gains { pitch: 0.269488, correction: 0.636749 },
    Gains { pitch: 0.286539, correction: 1.003938 },
    Gains { pitch: 0.328124, correction: 2.225436 },
    Gains { pitch: 0.328761, correction: 0.330278 },
    Gains { pitch: 0.336807, correction: 11.500983 },
    Gains { pitch: 0.339794, correction: 3.805726 },
    Gains { pitch: 0.344454, correction: 1.494626 },
    Gains { pitch: 0.346165, correction: 0.738748 },
    Gains { pitch: 0.363605, correction: 1.141454 },
    Gains { pitch: 0.398729, correction: 0.517614 },
    Gains { pitch: 0.415276, correction: 2.928666 },
    Gains { pitch: 0.416282, correction: 0.862935 },
    Gains { pitch: 0.423421, correction: 1.87331 },
    Gains { pitch: 0.444151, correction: 0.202244 },
    Gains { pitch: 0.445842, correction: 1.301113 },
    Gains { pitch: 0.455671, correction: 5.519512 },
    Gains { pitch: 0.484764, correction: 0.387607 },
    Gains { pitch: 0.488696, correction: 0.967884 },
    Gains { pitch: 0.48873, correction: 0.666771 },
    Gains { pitch: 0.508189, correction: 1.516224 },
    Gains { pitch: 0.508792, correction: 2.348662 },
    Gains { pitch: 0.531504, correction: 3.88387 },
    Gains { pitch: 0.548649, correction: 1.112861 },
    Gains { pitch: 0.551182, correction: 0.514986 },
    Gains { pitch: 0.564397, correction: 1.74203 },
    Gains { pitch: 0.566598, correction: 0.796454 },
    Gains { pitch: 0.589255, correction: 3.081743 },
    Gains { pitch: 0.598816, correction: 1.271936 },
    Gains { pitch: 0.617654, correction: 0.333501 },
    Gains { pitch: 0.619073, correction: 2.040522 },
    Gains { pitch: 0.625282, correction: 0.950244 },
    Gains { pitch: 0.630798, correction: 0.594883 },
    Gains { pitch: 0.638918, correction: 4.863197 },
    Gains { pitch: 0.650102, correction: 1.464846 },
    Gains { pitch: 0.668412, correction: 0.747138 },
    Gains { pitch: 0.66949, correction: 2.583027 },
    Gains { pitch: 0.683757, correction: 1.125479 },
    Gains { pitch: 0.691216, correction: 1.739274 },
    Gains { pitch: 0.718441, correction: 3.297789 },
    Gains { pitch: 0.722608, correction: 0.902743 },
    Gains { pitch: 0.728827, correction: 2.194941 },
    Gains { pitch: 0.729586, correction: 0.633849 },
    Gains { pitch: 0.730907, correction: 7.432957 },
    Gains { pitch: 0.731017, correction: 0.431076 },
    Gains { pitch: 0.731543, correction: 1.387847 },
    Gains { pitch: 0.759183, correction: 1.04521 },
    Gains { pitch: 0.768606, correction: 1.789648 },
    Gains { pitch: 0.771245, correction: 4.085637 },
    Gains { pitch: 0.772613, correction: 0.778145 },
    Gains { pitch: 0.786483, correction: 1.283204 },
    Gains { pitch: 0.792467, correction: 2.412891 },
    Gains { pitch: 0.802393, correction: 0.544588 },
    Gains { pitch: 0.807156, correction: 0.255978 },
    Gains { pitch: 0.81428, correction: 1.544409 },
    Gains { pitch: 0.817839, correction: 0.938798 },
    Gains { pitch: 0.826959, correction: 2.910633 },
    Gains { pitch: 0.830453, correction: 0.684066 },
    Gains { pitch: 0.833431, correction: 1.171532 },
    Gains { pitch: 0.841208, correction: 1.908628 },
    Gains { pitch: 0.84644, correction: 5.333522 },
    Gains { pitch: 0.86828, correction: 0.841519 },
    Gains { pitch: 0.868662, correction: 1.43523 },
    Gains { pitch: 0.871449, correction: 3.675784 },
    Gains { pitch: 0.881317, correction: 2.245058 },
    Gains { pitch: 0.88202, correction: 0.480249 },
    Gains { pitch: 0.882476, correction: 1.105804 },
    Gains { pitch: 0.902856, correction: 0.68485 },
    Gains { pitch: 0.904419, correction: 1.682113 },
    Gains { pitch: 0.909384, correction: 2.787801 },
    Gains { pitch: 0.916558, correction: 7.500981 },
    Gains { pitch: 0.918444, correction: 0.950341 },
    Gains { pitch: 0.919721, correction: 1.296319 },
    Gains { pitch: 0.940272, correction: 4.682978 },
    Gains { pitch: 0.940273, correction: 1.991736 },
    Gains { pitch: 0.950291, correction: 3.507281 },
    Gains { pitch: 0.957455, correction: 1.116284 },
    Gains { pitch: 0.957723, correction: 0.793034 },
    Gains { pitch: 0.958217, correction: 1.497824 },
    Gains { pitch: 0.962628, correction: 2.514156 },
    Gains { pitch: 0.968507, correction: 0.588605 },
    Gains { pitch: 0.974739, correction: 0.339933 },
    Gains { pitch: 0.991738, correction: 1.750201 },
    Gains { pitch: 0.99721, correction: 0.936131 },
    Gains { pitch: 1.002422, correction: 1.250008 },
    Gains { pitch: 1.00604, correction: 2.167232 },
    Gains { pitch: 1.008848, correction: 3.12994 },
    Gains { pitch: 1.014404, correction: 5.842819 },
    Gains { pitch: 1.027798, correction: 4.287319 },
    Gains { pitch: 1.039404, correction: 1.489295 },
    Gains { pitch: 1.039628, correction: 8.947958 },
    Gains { pitch: 1.043214, correction: 0.765733 },
    Gains { pitch: 1.045089, correction: 2.537806 },
    Gains { pitch: 1.058994, correction: 1.031496 },
    Gains { pitch: 1.060415, correction: 0.478612 },
    Gains { pitch: 1.072132, correction: 12.8 },
    Gains { pitch: 1.074778, correction: 1.910049 },
    Gains { pitch: 1.07657, correction: 15.9999 },
    Gains { pitch: 1.107853, correction: 3.843067 },
    Gains { pitch: 1.110673, correction: 1.228576 },
    Gains { pitch: 1.110969, correction: 2.758471 },
    Gains { pitch: 1.140058, correction: 1.603077 },
    Gains { pitch: 1.155384, correction: 0.668935 },
    Gains { pitch: 1.176229, correction: 6.717108 },
    Gains { pitch: 1.179008, correction: 2.01194 },
    Gains { pitch: 1.187735, correction: 0.963552 },
    Gains { pitch: 1.199569, correction: 4.891432 },
    Gains { pitch: 1.206311, correction: 3.316329 },
    Gains { pitch: 1.215323, correction: 2.507536 },
    Gains { pitch: 1.22315, correction: 1.387102 },
    Gains { pitch: 1.296012, correction: 9.684225 },
];
