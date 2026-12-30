//! ACELP adaptive codebook quantizer, ISO/IEC 23003-3:2020 §7.14.5.1.
//! The quantizer operates on the integer core sample clock.
use super::{AACCodecResult, UsacConfig};
use wire_codec::{BitCursor, FieldSpec};

/// Raw 9-bit absolute or 6-bit relative adaptive-codebook address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PitchIndex {
    Absolute(u16),
    Relative(u8),
}

/// Positive delay measured in quarters of a core sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PitchLag(u16);

impl PitchLag {
    pub(crate) const RESOLUTION: u16 = 4;

    /// Upper bound over all supported core rates, before rounding.
    #[cfg(feature = "decode")]
    pub(crate) const MAX_WHOLE: usize = Scale::at_rate(Scale::MAX_CORE_HZ).maximum() as usize;

    /// The bass post-filter clips the rounded lag to the relative
    /// addressing range even where absolute addresses extend beyond it.
    pub(crate) fn postfilter_limit(config: &UsacConfig) -> Option<usize> {
        Scale::new(config).map(|s| usize::from(s.maximum()))
    }

    pub const fn quarters(self) -> u16 {
        self.0
    }

    /// Integer delay before interpolation.
    pub const fn whole_samples(self) -> u16 {
        self.0 / Self::RESOLUTION
    }

    /// Fractional delay, from zero to three quarter samples.
    pub const fn fraction(self) -> u8 {
        (self.0 % Self::RESOLUTION) as u8
    }

    /// Pitch sharpening rounds a half-sample tie toward the shorter delay.
    pub(crate) fn rounded_samples(self) -> usize {
        usize::from(self.whole_samples())
            + usize::from(u16::from(self.fraction()) > Self::RESOLUTION / 2)
    }
}

// The minimum lag fixes all three quantizer segments. Only derive
// pitch in the verified LPD clock range. The raw syntax remains usable
// at other rates, including explicit frequencies.
#[derive(Clone, Copy)]
struct Scale {
    minimum: u16,
}

impl Scale {
    const MIN_CORE_HZ: u64 = 6_000;
    const MAX_CORE_HZ: u64 = 24_000;

    fn new(config: &UsacConfig) -> Option<Self> {
        let frame = config.frame_length();
        // FDK and libxaac first establish an integer core rate. A
        // fractional 3/8 clock can otherwise round up to the next lag.
        let core_hz = u64::from(config.frequency().hz()) * u64::from(frame.core_samples())
            / u64::from(frame.output_samples());
        (Self::MIN_CORE_HZ..=Self::MAX_CORE_HZ)
            .contains(&core_hz)
            .then(|| Self::at_rate(core_hz))
    }

    const fn at_rate(core_hz: u64) -> Self {
        const REFERENCE_HZ: u64 = 12_800;
        const MIN_AT_REFERENCE: u64 = 34;
        let minimum = (core_hz * MIN_AT_REFERENCE + REFERENCE_HZ / 2) / REFERENCE_HZ;
        Self {
            minimum: minimum as u16,
        }
    }

    // TMAX scales by six samples per unit change of TMIN.
    const fn maximum(self) -> u16 {
        const MAX_INTERCEPT: u16 = 27;
        const MAX_SLOPE: u16 = 6;
        MAX_INTERCEPT + MAX_SLOPE * self.minimum
    }

    fn absolute(self, index: u16) -> PitchLag {
        const HALF_START_SUM: u16 = 162;
        const WHOLE_START: u16 = 160;
        const QUARTER: u16 = PitchLag::RESOLUTION;
        const HALF: u16 = QUARTER / 2;
        let half_start = HALF_START_SUM - self.minimum;
        let quarter_count = (half_start - self.minimum) * QUARTER;
        let half_count = (WHOLE_START - half_start) * HALF;
        // At low rates an interval can run beyond the last 9-bit
        // address. Do not clip absolute addresses to the window limit.
        if index < quarter_count {
            PitchLag(self.minimum * QUARTER + index)
        } else if index < quarter_count + half_count {
            PitchLag(half_start * QUARTER + (index - quarter_count) * HALF)
        } else {
            PitchLag((WHOLE_START + (index - quarter_count - half_count)) * QUARTER)
        }
    }

    fn relative_start(self, lag: PitchLag) -> u16 {
        const BELOW: u16 = 8;
        const WIDTH: u16 = 16;
        (lag.whole_samples() - BELOW).clamp(self.minimum, self.maximum() - (WIDTH - 1))
    }
}

// A 1024-sample core has two independent groups of two subframes per
// division. A 768-sample core has one group of three. Both relative
// indices in the latter use the same window, as in libxaac and FDK.
#[derive(Clone, Copy)]
pub(super) struct PitchBook(Addressing);

#[derive(Clone, Copy)]
enum Addressing {
    Absolute(Option<Scale>),
    Relative(Option<u16>),
}

impl PitchBook {
    pub(super) fn new(config: &UsacConfig) -> Self {
        Self(Addressing::Absolute(Scale::new(config)))
    }

    pub(super) fn read(
        &mut self,
        b: &mut impl BitCursor,
        field: FieldSpec,
    ) -> AACCodecResult<(PitchIndex, Option<PitchLag>)> {
        match self.0 {
            Addressing::Absolute(scale) => {
                let raw = b.u16_bits(field, 9)?;
                let (lag, start) = scale
                    .map(|s| {
                        let lag = s.absolute(raw);
                        (lag, s.relative_start(lag))
                    })
                    .unzip();
                self.0 = Addressing::Relative(start);
                Ok((PitchIndex::Absolute(raw), lag))
            }
            Addressing::Relative(start) => {
                let raw = b.u8_bits(field, 6)?;
                let lag = start.map(|base| PitchLag(base * PitchLag::RESOLUTION + u16::from(raw)));
                Ok((PitchIndex::Relative(raw), lag))
            }
        }
    }
}

#[cfg(test)]
#[test]
fn pitch_scale_uses_the_integer_core_frequency_for_each_sbr_ratio() {
    use wire_codec::WireDecode;
    let minimum = |bytes: &[u8]| {
        let cfg = UsacConfig::decode_exact(bytes).unwrap();
        Scale::new(&cfg).map(|s| s.minimum)
    };
    for (frame, expected) in [(0x1a, 48), (0x1b, 64), (0x1c, 32)] {
        assert_eq!(minimum(&[frame, 0x08, 0, 0x59, 0]), Some(expected));
    }
    // 16,565 Hz output at 8:3 gives a 6,211 Hz integer core.
    // Keeping 6,211.875 Hz through lag rounding would give 17.
    let explicit = |hz: u32| {
        let header = ((31 << 27) | (hz << 3) | 2).to_be_bytes();
        minimum(&[header.as_slice(), &[0x08, 0, 0x59, 0]].concat())
    };
    assert_eq!(explicit(16_565), Some(16));
    assert_eq!(explicit(15_999), None);
    assert_eq!(explicit(16_000), Some(16));
    assert_eq!(explicit(64_000), Some(64));
    assert_eq!(explicit(64_003), None);
}
