//! ISO/IEC 14496-3, Tables 4.103 and 4.157. TNS and prediction limits
//! depend on the AAC profile, in addition to the shared band table.

use crate::{
    mpeg4_configuration::audio_specific_config::sampling_frequency_index::KnownFrequencyIndex,
    raw_data_block::AacCoreConfig, transform::band_starts,
};

#[derive(Clone, Copy)]
pub(super) struct Bands {
    starts: &'static [usize],
    pub lines: usize,
    pub tns_limit: usize,
}

impl Bands {
    pub(super) fn new(config: AacCoreConfig, short: bool) -> Self {
        if config.low_delay().is_some() {
            debug_assert!(!short);
            let lines = config.samples_per_frame();
            let (starts, tns_limit) = match (lines, config.sample_rate()) {
                (512, 96000 | 88200 | 64000 | 48000) => (LD_512_48, 31),
                (512, 44100) => (LD_512_48, 32),
                (512, 32000) => (LD_512_32, 37),
                (512, 24000 | 22050 | 16000 | 12000 | 11025 | 8000 | 7350) => (LD_24, 31),
                (480, 96000 | 88200 | 64000 | 48000) => (LD_480_48, 31),
                (480, 44100) => (LD_480_48, 32),
                (480, 32000) => (LD_480_32, 37),
                (480, 24000 | 22050 | 16000 | 12000 | 11025 | 8000 | 7350) => {
                    (LD_24.split_at(30).0, 30)
                }
                _ => unreachable!("validated low-delay configuration"),
            };
            return Self {
                starts,
                lines,
                tns_limit,
            };
        }
        // Table 4.157. The scale factors are shared. Each TNS pair
        // gives the limits for long and short windows, respectively.
        let rate = KnownFrequencyIndex::from_hz(config.sample_rate())
            .expect("validated general audio configuration");
        use KnownFrequencyIndex::*;
        let (normal, ssr) = match rate {
            F96000 | F88200 => ((31, 9), (28, 7)),
            F64000 => ((34, 10), (27, 7)),
            F48000 => ((40, 14), (26, 6)),
            F44100 => ((42, 14), (26, 6)),
            F32000 => ((51, 14), (26, 6)),
            F24000 | F22050 => ((46, 14), (29, 7)),
            F16000 | F12000 | F11025 => ((42, 14), (23, 8)),
            F8000 | F7350 => ((39, 14), (19, 7)),
        };
        let (tns_long, tns_short) = if config.is_ssr() { ssr } else { normal };
        let (lines, tns_limit) = if short {
            (config.samples_per_frame() / 8, tns_short)
        } else {
            (config.samples_per_frame(), tns_long)
        };
        let starts = band_starts(rate, short, lines);
        Self {
            starts,
            lines,
            tns_limit,
        }
    }

    /// ISO/IEC 14496-3 §4.6.6 and ISO/IEC 13818-7:2004 Table 62.
    /// The 7350 Hz extension shares the 8 kHz band layout.
    pub(in crate::decode) fn prediction_limit(config: AacCoreConfig) -> usize {
        match config.sample_rate() {
            96000 | 88200 => 33,
            64000 => 38,
            48000 | 44100 | 32000 => 40,
            24000 | 22050 => 41,
            16000 | 12000 | 11025 => 37,
            8000 | 7350 => 34,
            _ => unreachable!("validated AAC Main configuration"),
        }
    }

    pub(super) fn count(self) -> usize {
        self.starts.len()
    }

    pub(super) fn offset(self, band: usize) -> usize {
        self.starts.get(band).copied().unwrap_or(self.lines)
    }
}

// Low-delay long windows, ISO/IEC 14496-3:2019 §4.5.4. Endpoints
// are supplied by lines. The 480-line 24 kHz table ends one band earlier.
const LD_512_48: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 60, 68, 76, 84, 92, 100, 112, 124,
    136, 148, 164, 184, 208, 236, 268, 300, 332, 364, 396, 428, 460,
];
const LD_480_48: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 96, 108, 120, 132,
    144, 156, 172, 188, 212, 240, 272, 304, 336, 368, 400, 432,
];
const LD_512_32: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 96, 108, 120, 132,
    144, 160, 176, 192, 212, 236, 260, 288, 320, 352, 384, 416, 448, 480,
];
const LD_480_32: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 60, 64, 72, 80, 88, 96, 104, 112, 124,
    136, 148, 164, 180, 200, 224, 256, 288, 320, 352, 384, 416, 448,
];
const LD_24: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 52, 60, 68, 80, 92, 104, 120, 140, 164, 192, 224,
    256, 288, 320, 352, 384, 416, 448, 480,
];
