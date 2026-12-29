//! ISO/IEC 14496-3 Tables 4.73–4.85, 4.103 and 4.157. Band starts are in
//! spectral lines. A shortened transform ends at line 960 or 120.

use crate::raw_data_block::AacCoreConfig;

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
        let (long_starts, short_starts, normal, ssr) = match config.sample_rate() {
            96000 | 88200 => (LONG_96, SHORT_96, (31, 9), (28, 7)),
            64000 => (LONG_64, SHORT_96, (34, 10), (27, 7)),
            48000 => (LONG_48, SHORT_48, (40, 14), (26, 6)),
            44100 => (LONG_48, SHORT_48, (42, 14), (26, 6)),
            32000 => (LONG_32, SHORT_48, (51, 14), (26, 6)),
            24000 | 22050 => (LONG_24, SHORT_24, (46, 14), (29, 7)),
            16000 | 12000 | 11025 => (LONG_16, SHORT_16, (42, 14), (23, 8)),
            8000 | 7350 => (LONG_8, SHORT_8, (39, 14), (19, 7)),
            _ => unreachable!("validated general audio configuration"),
        };
        let (tns_long, tns_short) = if config.is_ssr() { ssr } else { normal };
        let (starts, lines, tns_limit) = if short {
            (short_starts, config.samples_per_frame() / 8, tns_short)
        } else {
            (long_starts, config.samples_per_frame(), tns_long)
        };
        let starts = &starts[..starts.partition_point(|&start| start < lines)];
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

const LONG_96: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 96, 108, 120, 132,
    144, 156, 172, 188, 212, 240, 276, 320, 384, 448, 512, 576, 640, 704, 768, 832, 896, 960,
];
const LONG_64: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52, 56, 64, 72, 80, 88, 100, 112, 124, 140,
    156, 172, 192, 216, 240, 268, 304, 344, 384, 424, 464, 504, 544, 584, 624, 664, 704, 744, 784,
    824, 864, 904, 944, 984,
];
const LONG_32: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 88, 96, 108, 120, 132, 144, 160,
    176, 196, 216, 240, 264, 292, 320, 352, 384, 416, 448, 480, 512, 544, 576, 608, 640, 672, 704,
    736, 768, 800, 832, 864, 896, 928, 960, 992,
];
const LONG_48: &[usize] = LONG_32.split_at(49).0;
const LONG_24: &[usize] = &[
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 52, 60, 68, 76, 84, 92, 100, 108, 116, 124, 136,
    148, 160, 172, 188, 204, 220, 240, 260, 284, 308, 336, 364, 396, 432, 468, 508, 552, 600, 652,
    704, 768, 832, 896, 960,
];
const LONG_16: &[usize] = &[
    0, 8, 16, 24, 32, 40, 48, 56, 64, 72, 80, 88, 100, 112, 124, 136, 148, 160, 172, 184, 196, 212,
    228, 244, 260, 280, 300, 320, 344, 368, 396, 424, 456, 492, 532, 572, 616, 664, 716, 772, 832,
    896, 960,
];
const LONG_8: &[usize] = &[
    0, 12, 24, 36, 48, 60, 72, 84, 96, 108, 120, 132, 144, 156, 172, 188, 204, 220, 236, 252, 268,
    288, 308, 328, 348, 372, 396, 420, 448, 476, 508, 544, 580, 620, 664, 712, 764, 820, 880, 944,
];
const SHORT_96: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 32, 40, 48, 64, 92];
const SHORT_48: &[usize] = &[0, 4, 8, 12, 16, 20, 28, 36, 44, 56, 68, 80, 96, 112];
const SHORT_24: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 64, 76, 92, 108];
const SHORT_16: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 60, 72, 88, 108];
const SHORT_8: &[usize] = &[0, 4, 8, 12, 16, 20, 24, 28, 36, 44, 52, 60, 72, 88, 108];
