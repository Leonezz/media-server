//! MPEG-4 AAC SSR gain_control_data(), Table 4.12 and §4.6.12.
//! The lowest PQF band never has gain adjustments.

use wire_codec::{BitCursor, WireSchema};

use super::{DecodeError, Input, WindowSequence};

/// Adjustment level selector. Table 4.163 maps a code to a power of two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SsrLevel(u8);

impl SsrLevel {
    const BITS: u32 = 4;
    const UNITY_CODE: i8 = 4;

    pub const fn code(self) -> u8 {
        self.0
    }

    pub const fn exponent(self) -> i8 {
        self.0 as i8 - Self::UNITY_CODE
    }
}

/// Adjustment position relative to the beginning of its gain window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SsrLocation(u8);

impl SsrLocation {
    pub(in crate::decode) const STEP: usize = 8;

    pub const fn code(self) -> u8 {
        self.0
    }

    pub const fn sample(self) -> usize {
        self.0 as usize * Self::STEP
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.12.3.1")]
pub struct SsrAdjustment {
    /// Four-bit level selector for this change.
    #[wire(note = "The level is two raised to the power of this code minus four (Table 4.163).")]
    pub alevcode: SsrLevel,
    /// Position selector in steps of eight subband samples.
    #[wire(
        constraint = "4.6.12.3.1",
        note = "Strictly increasing in each window. Positions 14 and 15 are forbidden in the first transition window."
    )]
    pub aloccode: SsrLocation,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.12.3.1")]
#[wire_transient(
    adjust_num,
    constraint = "4.6.12.3.1",
    doc = "Number of gain changes in this subband window.",
    note = "A short region has only four distinct positions, including the last region of a long start."
)]
pub struct SsrGainWindow {
    /// Gain changes in chronological order.
    pub adjustments: Vec<SsrAdjustment>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.12.3.1")]
pub struct SsrGainBand {
    /// One long, two transition or eight short gain windows.
    pub windows: Vec<SsrGainWindow>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_3_2019, syntax = "4.4.2", semantics = "4.6.12")]
#[wire_transient(
    max_band,
    doc = "Number of controlled bands above the unmodified lowest PQF band."
)]
pub struct SsrGainControl {
    /// Signalled subbands in ascending order. Index 0 controls the second PQF band.
    pub bands: Vec<SsrGainBand>,
}

// The first transition region is the 112-sample flat part of a 256/32
// switched window. Width alone would admit two out-of-window locations.
#[derive(Clone, Copy)]
enum Region {
    Long,
    Flat,
    Short,
}

impl Region {
    fn for_sequence(sequence: WindowSequence) -> &'static [Self] {
        use Region::*;
        match sequence {
            WindowSequence::OnlyLong => &[Long],
            WindowSequence::LongStart => &[Flat, Short],
            WindowSequence::EightShort => &[Short; 8],
            WindowSequence::LongStop => &[Flat, Long],
        }
    }

    fn slots(self) -> u8 {
        match self {
            Self::Long => 32,
            Self::Flat => 14,
            Self::Short => 4,
        }
    }
}

impl SsrGainControl {
    const BAND_BITS: u32 = 2;

    pub(super) fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        sequence: WindowSequence,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let count = input.read(b, f.max_band, Self::BAND_BITS)?;
        let regions = Region::for_sequence(sequence);
        let mut bands = Vec::with_capacity(usize::from(count));
        for band in 0..count {
            bands.push(b.scope_indexed(f.bands, u32::from(band), |b| {
                let mut windows = Vec::with_capacity(regions.len());
                for (index, &region) in regions.iter().enumerate() {
                    windows.push(b.scope_indexed(SsrGainBand::F.windows, index as u32, |b| {
                        SsrGainWindow::read(b, input, region)
                    })?);
                }
                Ok::<_, DecodeError>(SsrGainBand { windows })
            })?);
        }
        Ok(Self { bands })
    }
}

impl SsrGainWindow {
    const COUNT_BITS: u32 = 3;

    fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        region: Region,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let start = input.pos;
        let count = input.read(b, f.adjust_num, Self::COUNT_BITS)?;
        let slots = region.slots();
        if count > slots {
            return Err(input.invalid(b, f.adjust_num, start, count));
        }
        let width = (slots - 1).ilog2() + 1;
        let mut adjustments: Vec<SsrAdjustment> = Vec::with_capacity(usize::from(count));
        for index in 0..count {
            let change = b.scope_indexed(f.adjustments, u32::from(index), |b| {
                let f = &SsrAdjustment::F;
                let alevcode = SsrLevel(input.read(b, f.alevcode, SsrLevel::BITS)?);
                let start = input.pos;
                let code = input.read(b, f.aloccode, width)?;
                let aloccode = SsrLocation(code);
                if code >= slots
                    || adjustments
                        .last()
                        .is_some_and(|prev| prev.aloccode >= aloccode)
                {
                    return Err(input.invalid(b, f.aloccode, start, code));
                }
                Ok(SsrAdjustment { alevcode, aloccode })
            })?;
            adjustments.push(change);
        }
        Ok(Self { adjustments })
    }
}
