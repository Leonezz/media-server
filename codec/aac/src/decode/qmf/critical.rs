//! Sub-sampled QMF pair for USAC harmonic bandwidth extension.
//! ISO/IEC 23003-3:2020 §7.5.4.2, Figures 10–11 and Table 120.
//! Two input slots produce one row at twice the frequency resolution.

use super::{Bank, C, OnceLock, PI, Plan, Row, SILENCE, Work, prototype_window};

const START: [usize; 33] = [
    0, 0, 0, 0, 0, 0, 0, 2, 2, 2, 4, 4, 4, 4, 4, 6, 6, 6, 8, 8, 8, 8, 8, 10, 10, 10, 12, 12, 12,
    12, 12, 12, 12,
];

fn plan(n: usize) -> &'static Plan {
    // M_S is a multiple of four up to 20. Analysis uses 2 M_S.
    static PLANS: [OnceLock<Plan>; 10] = [const { OnceLock::new() }; 10];
    PLANS[n / 4 - 1].get_or_init(|| {
        Plan::modulated(
            n,
            prototype_window(n),
            |bin| C::from_polar(1., -PI * bin),
            |bin| C::from_polar(1. / n as f64, -PI * 0.5 * bin),
        )
    })
}

#[derive(Clone)]
pub(in crate::decode) struct Critical {
    start: usize,
    rotation: Vec<C>,
    synthesis: Vec<f64>,
    analysis: Vec<f64>,
    pending: Vec<f64>,
}

impl Critical {
    pub(in crate::decode) fn new(kx: usize, bank: Bank) -> Self {
        let m = 4 * ((kx + 4) / 8 + 1);
        // Table 120 selects the nominal start. Keep the entire synthesis
        // window inside the 16/24 actual analysis bands at higher ratios,
        // as in the QMF transposers in FDK AAC and libxaac.
        let start = START[kx].min(bank.analysis_bands() - m);
        let rotation = (start..start + m)
            .map(|k| {
                C::from_polar(
                    1.,
                    PI * 0.5 * (start as f64 - (k as f64 + 0.5) * 191. / 64.),
                )
            })
            .collect();
        Self {
            start,
            rotation,
            synthesis: vec![0.; 20 * m],
            analysis: vec![0.; 20 * m],
            // Align the two polyphase origins. The analysis window reads
            // the last M_S - 1 samples of the preceding pair first.
            pending: vec![0.; m - 1],
        }
    }

    pub(in crate::decode) fn process(&mut self, input: &[Row], mut push: impl FnMut(&Row)) {
        let m = self.rotation.len();
        let synth = plan(m);
        let analysis = plan(2 * m);
        let mut work = Work::new();
        let mut stage = Vec::with_capacity(3 * m);
        let mut real = SILENCE;
        let mut gamma = SILENCE;
        for pair in input.as_chunks::<2>().0 {
            stage.clear();
            stage.extend_from_slice(&self.pending);
            for row in pair {
                for (i, &twiddle) in self.rotation.iter().enumerate() {
                    real[i].re = (row[self.start + i] * twiddle).re;
                }
                synth.synthesize(&mut self.synthesis, &real, &mut work, |v| stage.push(v));
            }
            self.pending.copy_from_slice(&stage[2 * m..]);
            self.analysis.copy_within(..18 * m, 2 * m);
            for (slot, &v) in self.analysis[..2 * m].iter_mut().rev().zip(&stage) {
                *slot = v;
            }
            analysis.analyze(&self.analysis, &mut gamma[2 * self.start..], &mut work);
            push(&gamma);
        }
    }
}
